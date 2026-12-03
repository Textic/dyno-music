//! Native Rust audio decoders implementing `rodio::Source<Item = f32>`.
//!
//! - `OpusTrackDecoder`: parses WebM (`MkvReader`) or Ogg (`OggReader`) containers with Symphonia
//!   and decodes Opus packets natively using pure-Rust `rusty_opus::OpusDecoder` at 48 kHz.
//! - `ContainerDecoder`: delegates AAC-MP4 / ADTS / MP3 streams to `rodio::Decoder`.

use std::io::BufReader;
use std::num::NonZero;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rodio::decoder::DecoderBuilder;
use rodio::source::SeekError;
use rodio::Source;
use rusty_opus::OpusDecoder;
use symphonia::core::codecs::CODEC_TYPE_OPUS;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::units::{Time, TimeBase};
use symphonia::default::formats::{MkvReader, OggReader};

use crate::audio_buffer::{BufferedMedia, StreamReader};

const OPUS_RATE: u32 = 48_000;
const OPUS_MAX_FRAME_SAMPLES: usize = 5760;
const SEEK_PREROLL: Duration = Duration::from_millis(80);

pub struct OpusTrackDecoder {
    reader: Box<dyn FormatReader>,
    track_id: u32,
    time_base: TimeBase,
    duration: Option<Duration>,
    decoder: OpusDecoder,
    channels: usize,
    pcm: Vec<f32>,
    pcm_offset: usize,
    pending_skip_samples: usize,
}

impl OpusTrackDecoder {
    pub fn open_webm(source: StreamReader, fallback_duration_ms: u64) -> anyhow::Result<Self> {
        let mss = MediaSourceStream::new(Box::new(source), Default::default());
        let opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let reader = MkvReader::try_new(mss, &opts).context("failed to open WebM/Matroska stream")?;
        Self::from_reader(Box::new(reader), fallback_duration_ms)
    }

    #[allow(dead_code)]
    pub fn open_ogg(source: StreamReader, fallback_duration_ms: u64) -> anyhow::Result<Self> {
        let mss = MediaSourceStream::new(Box::new(source), Default::default());
        let opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let reader = OggReader::try_new(mss, &opts).context("failed to open Ogg Opus stream")?;
        Self::from_reader(Box::new(reader), fallback_duration_ms)
    }

    fn from_reader(reader: Box<dyn FormatReader>, fallback_duration_ms: u64) -> anyhow::Result<Self> {
        let track = reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec == CODEC_TYPE_OPUS)
            .or_else(|| reader.default_track())
            .ok_or_else(|| anyhow::anyhow!("no Opus audio track in container"))?;

        let track_id = track.id;
        let channels = track
            .codec_params
            .channels
            .map(|c| c.count())
            .unwrap_or(2)
            .clamp(1, 2);
        let time_base = track.codec_params.time_base.unwrap_or(TimeBase::new(1, 1000));
        let duration = track
            .codec_params
            .n_frames
            .map(|n| {
                let t = time_base.calc_time(n);
                Duration::from_secs(t.seconds) + Duration::from_secs_f64(t.frac)
            })
            .or_else(|| (fallback_duration_ms > 0).then(|| Duration::from_millis(fallback_duration_ms)));

        let decoder = OpusDecoder::new(OPUS_RATE as i32, channels)
            .map_err(|e| anyhow::anyhow!("failed to initialize Opus decoder: {e:?}"))?;

        Ok(Self {
            reader,
            track_id,
            time_base,
            duration,
            decoder,
            channels,
            pcm: Vec::with_capacity(OPUS_MAX_FRAME_SAMPLES * channels),
            pcm_offset: 0,
            pending_skip_samples: 0,
        })
    }

    fn fill_next_packet(&mut self) -> bool {
        self.pcm.clear();
        self.pcm_offset = 0;

        loop {
            let pkt = match self.reader.next_packet() {
                Ok(p) => p,
                Err(SymphoniaError::ResetRequired) => continue,
                Err(_) => return false,
            };
            if pkt.track_id() != self.track_id || pkt.buf().is_empty() {
                continue;
            }
            let buf_len = OPUS_MAX_FRAME_SAMPLES * self.channels;
            self.pcm.resize(buf_len, 0.0);
            match self.decoder.decode(pkt.buf(), OPUS_MAX_FRAME_SAMPLES, &mut self.pcm) {
                Ok(frames) if frames > 0 => {
                    let mut total_samples = frames * self.channels;
                    self.pcm.truncate(total_samples);
                    if self.pending_skip_samples > 0 {
                        let skip = self.pending_skip_samples.min(total_samples);
                        self.pcm_offset = skip;
                        self.pending_skip_samples -= skip;
                        if self.pcm_offset >= total_samples {
                            self.pcm.clear();
                            self.pcm_offset = 0;
                            continue;
                        }
                        total_samples -= skip;
                    }
                    if total_samples > 0 {
                        return true;
                    }
                }
                Ok(_) => continue,
                Err(_) => continue,
            }
        }
    }
}

impl Iterator for OpusTrackDecoder {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pcm_offset >= self.pcm.len() {
            if !self.fill_next_packet() {
                return None;
            }
        }
        let sample = self.pcm[self.pcm_offset];
        self.pcm_offset += 1;
        Some(sample)
    }
}

impl Source for OpusTrackDecoder {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> NonZero<u16> {
        NonZero::new(self.channels as u16).expect("channels clamped to >= 1")
    }

    fn sample_rate(&self) -> NonZero<u32> {
        NonZero::new(OPUS_RATE).expect("non-zero Opus sample rate")
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let seek_pos = pos.saturating_sub(SEEK_PREROLL);
        let time = Time::new(seek_pos.as_secs(), seek_pos.subsec_nanos() as f64 / 1_000_000_000.0);
        let seeked = self
            .reader
            .seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|_| SeekError::NotSupported {
                underlying_source: "OpusTrackDecoder",
            })?;

        self.pcm.clear();
        self.pcm_offset = 0;

        // Re-instantiate Opus state cleanly so stale CELT/SILK state never bleeds across seeks.
        if let Ok(fresh) = OpusDecoder::new(OPUS_RATE as i32, self.channels) {
            self.decoder = fresh;
        }

        let actual_time = self.time_base.calc_time(seeked.actual_ts);
        let actual_dur = Duration::from_secs(actual_time.seconds) + Duration::from_secs_f64(actual_time.frac);
        let delta = pos.saturating_sub(actual_dur);
        let skip_frames = (delta.as_secs_f64() * f64::from(OPUS_RATE)).round() as usize;
        self.pending_skip_samples = skip_frames * self.channels;
        Ok(())
    }
}

pub enum TrackDecoder {
    Opus(Box<OpusTrackDecoder>),
    Container(rodio::Decoder<BufReader<StreamReader>>),
}

impl Iterator for TrackDecoder {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            TrackDecoder::Opus(d) => d.next(),
            TrackDecoder::Container(d) => d.next(),
        }
    }
}

impl Source for TrackDecoder {
    fn current_span_len(&self) -> Option<usize> {
        match self {
            TrackDecoder::Opus(d) => d.current_span_len(),
            TrackDecoder::Container(d) => d.current_span_len(),
        }
    }

    fn channels(&self) -> NonZero<u16> {
        match self {
            TrackDecoder::Opus(d) => d.channels(),
            TrackDecoder::Container(d) => d.channels(),
        }
    }

    fn sample_rate(&self) -> NonZero<u32> {
        match self {
            TrackDecoder::Opus(d) => d.sample_rate(),
            TrackDecoder::Container(d) => d.sample_rate(),
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        match self {
            TrackDecoder::Opus(d) => d.total_duration(),
            TrackDecoder::Container(d) => d.total_duration(),
        }
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        match self {
            TrackDecoder::Opus(d) => d.try_seek(pos),
            TrackDecoder::Container(d) => d.try_seek(pos),
        }
    }
}

/// Opens the appropriate native decoder for a `BufferedMedia` stream.
pub fn open_decoder(media: &Arc<BufferedMedia>, opus: bool, duration_ms: u64) -> anyhow::Result<TrackDecoder> {
    let reader = media.open_reader();
    if opus {
        return Ok(TrackDecoder::Opus(Box::new(OpusTrackDecoder::open_webm(reader, duration_ms)?)));
    }
    let byte_len = reader.byte_len();
    let seekable = reader.is_seekable();
    let mut builder = DecoderBuilder::new().with_data(BufReader::new(reader));
    if let Some(len) = byte_len {
        builder = builder.with_byte_len(len);
    }
    builder = builder.with_seekable(seekable).with_gapless(true);
    let decoder = builder.build().context("failed to initialize container audio decoder")?;
    Ok(TrackDecoder::Container(decoder))
}
