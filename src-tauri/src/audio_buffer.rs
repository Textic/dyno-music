//! Concurrent, seek-aware HTTP byte-range and HLS segment audio buffer.
//!
//! Splits progressive downloads into fixed blocks (`64 KiB` first block for instant startup, then
//! `256 KiB` blocks) fetched by up to 4 concurrent async workers prioritizing the block the
//! decoder needs next. Supports sliding-window eviction for > 40 MiB mixes and seamless URL
//! refresh / HLS fallback if `googlevideo` rejects a chunk with HTTP 403.

use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use bytes::Bytes;
use reqwest::header;
use symphonia::core::io::MediaSource;

use crate::hls;
use crate::stream_resolver::StreamMedia;
use crate::ytm_api::http_client;

const FIRST_BLOCK_BYTES: u64 = 32 * 1024;
const BLOCK_BYTES: u64 = 256 * 1024;
const WORKER_COUNT: usize = 4;
const BLOCK_RETRIES: u32 = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const WINDOWED_THRESHOLD: u64 = 40 * 1024 * 1024;
const WINDOW_AHEAD_BLOCKS: usize = 40;
const WINDOW_BEHIND_BLOCKS: usize = 8;

pub type RefreshFn =
    Arc<dyn Fn(bool) -> Pin<Box<dyn Future<Output = anyhow::Result<StreamMedia>> + Send>> + Send + Sync>;

fn block_start(idx: usize) -> u64 {
    if idx == 0 {
        0
    } else {
        FIRST_BLOCK_BYTES + (idx as u64 - 1) * BLOCK_BYTES
    }
}

fn block_of(pos: u64) -> usize {
    if pos < FIRST_BLOCK_BYTES {
        0
    } else {
        1 + ((pos - FIRST_BLOCK_BYTES) / BLOCK_BYTES) as usize
    }
}

fn block_count(total_bytes: u64) -> usize {
    if total_bytes == 0 {
        0
    } else {
        block_of(total_bytes - 1) + 1
    }
}

struct SharedState {
    blocks: Vec<Option<Bytes>>,
    in_flight: Vec<bool>,
    /// Cumulative byte ends for HLS segments (whose raw compressed sizes vary per chunk).
    hls_offsets: Option<Vec<u64>>,
    total_bytes: Option<u64>,
    want_block: usize,
    readers: usize,
    next_reader_id: u64,
    reader_blocks: Vec<(u64, usize)>,
    windowed: bool,
    cancelled: bool,
    finished: bool,
    error: Option<String>,
}

impl SharedState {
    fn in_window(&self, idx: usize) -> bool {
        !self.windowed
            || self.reader_blocks.is_empty()
            || self
                .reader_blocks
                .iter()
                .any(|&(_, w)| idx + WINDOW_BEHIND_BLOCKS >= w && idx < w + WINDOW_AHEAD_BLOCKS)
    }

    fn all_blocks_ready_or_hls_done(&self) -> bool {
        if self.hls_offsets.is_some() {
            self.finished
        } else {
            self.blocks.iter().all(Option::is_some)
        }
    }
}

pub struct BufferedMedia {
    shared: Mutex<SharedState>,
    notify: Condvar,
}

impl BufferedMedia {
    pub fn spawn(rt: &tokio::runtime::Handle, initial: StreamMedia, refresh: RefreshFn) -> Arc<Self> {
        let (num_blocks, total_bytes, is_hls, windowed) = match &initial {
            StreamMedia::Progressive { size, .. } => {
                (block_count(*size), Some(*size), false, *size >= WINDOWED_THRESHOLD)
            }
            StreamMedia::Hls { segments, .. } => (segments.len(), None, true, false),
        };

        let media = Arc::new(Self {
            shared: Mutex::new(SharedState {
                blocks: vec![None; num_blocks],
                in_flight: vec![false; num_blocks],
                hls_offsets: is_hls.then(|| vec![0u64; num_blocks]),
                total_bytes,
                want_block: 0,
                readers: 1,
                next_reader_id: 1,
                reader_blocks: Vec::new(),
                windowed,
                cancelled: false,
                finished: num_blocks == 0,
                error: None,
            }),
            notify: Condvar::new(),
        });

        let media_clone = Arc::clone(&media);
        rt.spawn(async move {
            run_download_pool(media_clone, initial, refresh).await;
        });

        media
    }

    pub fn open_reader(self: &Arc<Self>) -> StreamReader {
        let mut st = self.shared.lock().unwrap();
        let id = st.next_reader_id;
        st.next_reader_id += 1;
        st.readers += 1;
        st.reader_blocks.push((id, 0));
        drop(st);
        StreamReader {
            media: Arc::clone(self),
            reader_id: id,
            pos: 0,
        }
    }

    pub fn cancel(&self) {
        let mut st = self.shared.lock().unwrap();
        st.cancelled = true;
        self.notify.notify_all();
    }

    /// Returns the terminal download error if the stream aborted abnormally (e.g. HTTP 403),
    /// or `None` for normal playback / manual cancellation.
    pub fn stream_error(&self) -> Option<String> {
        self.shared.lock().unwrap().error.clone()
    }

    fn byte_len(&self) -> Option<u64> {
        self.shared.lock().unwrap().total_bytes
    }

    fn is_seekable(&self) -> bool {
        self.byte_len().is_some()
    }
}

pub struct StreamReader {
    media: Arc<BufferedMedia>,
    reader_id: u64,
    pos: u64,
}

impl StreamReader {
    fn release(&self) {
        let mut st = self.media.shared.lock().unwrap();
        st.reader_blocks.retain(|(id, _)| *id != self.reader_id);
        st.readers = st.readers.saturating_sub(1);
        if st.readers == 0 {
            st.cancelled = true;
        }
        self.media.notify.notify_all();
    }
}

impl Drop for StreamReader {
    fn drop(&mut self) {
        self.release();
    }
}

impl Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let mut st = self.media.shared.lock().unwrap();
        loop {
            if st.cancelled {
                let msg = st.error.clone().unwrap_or_else(|| "stream cancelled".to_string());
                // Never return ErrorKind::Interrupted: Symphonia's MediaSourceStream and
                // std::io::Read::read_exact retry EINTR in a tight loop, freezing the audio thread
                // and deadlocking cpal::Stream::drop().
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, msg));
            }
            if let Some(total) = st.total_bytes
                && self.pos >= total
            {
                return Ok(0);
            }

            if let Some(ref offsets) = st.hls_offsets {
                // Find the HLS segment covering `self.pos`.
                let mut prev_end = 0u64;
                let mut found_idx = None;
                for (i, &seg_end) in offsets.iter().enumerate() {
                    if seg_end == 0 {
                        // This segment is still downloading.
                        break;
                    }
                    if self.pos < seg_end {
                        found_idx = Some((i, (self.pos - prev_end) as usize));
                        break;
                    }
                    prev_end = seg_end;
                }

                if let Some((idx, offset_in_seg)) = found_idx {
                    if let Some(chunk) = st.blocks.get(idx).and_then(|b| b.as_ref()) {
                        let available = &chunk[offset_in_seg..];
                        let n = available.len().min(buf.len());
                        buf[..n].copy_from_slice(&available[..n]);
                        self.pos += n as u64;
                        return Ok(n);
                    }
                } else if st.finished {
                    return Ok(0);
                }

                if let Some(err) = &st.error {
                    return Err(io::Error::other(err.clone()));
                }
                st = self.media.notify.wait(st).unwrap();
                continue;
            }

            // Progressive fixed-block byte-range layout.
            let idx = block_of(self.pos);
            if idx >= st.blocks.len() {
                return Ok(0);
            }
            if let Some(slot) = st.reader_blocks.iter_mut().find(|(id, _)| *id == self.reader_id) {
                slot.1 = idx;
            }
            st.want_block = idx;
            self.media.notify.notify_all();

            if let Some(chunk) = st.blocks[idx].as_ref() {
                let start = block_start(idx);
                let in_block = (self.pos - start) as usize;
                if in_block < chunk.len() {
                    let available = &chunk[in_block..];
                    let n = available.len().min(buf.len());
                    buf[..n].copy_from_slice(&available[..n]);
                    self.pos += n as u64;
                    return Ok(n);
                }
                // Guard against truncated progressive chunks so readers never block forever.
                return Ok(0);
            }

            if let Some(err) = &st.error {
                return Err(io::Error::other(err.clone()));
            }
            st = self.media.notify.wait(st).unwrap();
        }
    }
}

impl Seek for StreamReader {
    fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
        let total = self
            .media
            .byte_len()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "seeking unavailable on live/HLS stream"))?;
        let next: i64 = match style {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::Current(d) => self.pos as i64 + d,
            SeekFrom::End(d) => total as i64 + d,
        };
        if next < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek position"));
        }
        self.pos = (next as u64).min(total);
        let idx = block_of(self.pos);
        let mut st = self.media.shared.lock().unwrap();
        st.want_block = idx;
        self.media.notify.notify_all();
        Ok(self.pos)
    }
}

impl MediaSource for StreamReader {
    fn is_seekable(&self) -> bool {
        self.media.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.media.byte_len()
    }
}

async fn run_download_pool(media: Arc<BufferedMedia>, initial: StreamMedia, refresh: RefreshFn) {
    let is_hls = matches!(initial, StreamMedia::Hls { .. });
    let source = Arc::new(tokio::sync::RwLock::new((initial, 0u32)));
    let refresh_lock = Arc::new(tokio::sync::Mutex::new(0u32));

    // HLS downloads segments sequentially so cumulative byte offsets remain monotonic.
    let workers = if is_hls { 1 } else { WORKER_COUNT };

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let media = Arc::clone(&media);
        let source = Arc::clone(&source);
        let refresh = Arc::clone(&refresh);
        let refresh_lock = Arc::clone(&refresh_lock);

        handles.push(tokio::spawn(async move {
            loop {
                let idx = match claim_next_block(&media) {
                    Claim::Block(i) => i,
                    Claim::Done => break,
                    Claim::Wait => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };

                match fetch_block(&media, &source, &refresh, &refresh_lock, idx).await {
                    Ok(bytes) => {
                        let mut st = media.shared.lock().unwrap();
                        if let Some(ref mut offsets) = st.hls_offsets {
                            let prev = if idx == 0 { 0 } else { offsets[idx - 1] };
                            let end = prev + bytes.len() as u64;
                            offsets[idx] = end;
                            if idx + 1 == offsets.len() {
                                st.total_bytes = Some(end);
                                st.finished = true;
                            }
                        }
                        st.blocks[idx] = Some(bytes);
                        st.in_flight[idx] = false;
                        // Evict stale windowed blocks far from any active reader.
                        if st.windowed {
                            for i in 0..st.blocks.len() {
                                if !st.in_flight[i] && !st.in_window(i) {
                                    st.blocks[i] = None;
                                }
                            }
                        }
                        media.notify.notify_all();
                    }
                    Err(err) => {
                        let mut st = media.shared.lock().unwrap();
                        st.in_flight[idx] = false;
                        st.error = Some(err.to_string());
                        st.cancelled = true;
                        media.notify.notify_all();
                        break;
                    }
                }
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    // Release initial reader reservation once the pool finishes (open StreamReaders keep it alive).
    let mut st = media.shared.lock().unwrap();
    if st.all_blocks_ready_or_hls_done() {
        st.finished = true;
    }
    media.notify.notify_all();
}

enum Claim {
    Block(usize),
    Wait,
    Done,
}

fn claim_next_block(media: &BufferedMedia) -> Claim {
    let mut st = media.shared.lock().unwrap();
    if st.cancelled || st.error.is_some() || st.finished {
        return Claim::Done;
    }
    let len = st.blocks.len();
    if st.hls_offsets.is_some() {
        for i in 0..len {
            if st.blocks[i].is_none() && !st.in_flight[i] {
                st.in_flight[i] = true;
                return Claim::Block(i);
            }
        }
        return Claim::Done;
    }

    let start = st.want_block.min(len.saturating_sub(1));
    let mut candidate = None;
    for offset in 0..len {
        let idx = (start + offset) % len;
        if st.blocks[idx].is_none() && !st.in_flight[idx] && st.in_window(idx) {
            candidate = Some(idx);
            break;
        }
    }
    match candidate {
        Some(idx) => {
            st.in_flight[idx] = true;
            Claim::Block(idx)
        }
        None if st.blocks.iter().all(Option::is_some) => Claim::Done,
        None => Claim::Wait,
    }
}

async fn fetch_block(
    media: &BufferedMedia,
    source: &Arc<tokio::sync::RwLock<(StreamMedia, u32)>>,
    refresh: &RefreshFn,
    refresh_lock: &Arc<tokio::sync::Mutex<u32>>,
    idx: usize,
) -> anyhow::Result<Bytes> {
    let mut attempts = 0u32;
    loop {
        if media.shared.lock().unwrap().cancelled {
            anyhow::bail!("cancelled");
        }

        let (current, req_gen) = source.read().await.clone();
        let current_is_hls = matches!(current, StreamMedia::Hls { .. });
        let res = match &current {
            StreamMedia::Progressive {
                url,
                size,
                user_agent,
                cookie,
                ..
            } => {
                let start = block_start(idx);
                let chunk_sz = if idx == 0 { FIRST_BLOCK_BYTES } else { BLOCK_BYTES };
                let end = (start + chunk_sz - 1).min(size.saturating_sub(1));
                let mut req = http_client()
                    .get(url)
                    .header(header::USER_AGENT, user_agent)
                    .header(header::RANGE, format!("bytes={start}-{end}"))
                    .timeout(REQUEST_TIMEOUT);
                if let Some(c) = cookie {
                    req = req.header(header::COOKIE, c);
                }
                req.send().await
            }
            StreamMedia::Hls {
                segments,
                user_agent,
            } => {
                let seg_url = segments
                    .get(idx)
                    .ok_or_else(|| anyhow::anyhow!("HLS segment index out of range"))?;
                http_client()
                    .get(seg_url)
                    .header(header::USER_AGENT, user_agent)
                    .timeout(REQUEST_TIMEOUT)
                    .send()
                    .await
            }
        };

        match res {
            Ok(resp) if resp.status().is_success() || resp.status() == reqwest::StatusCode::PARTIAL_CONTENT => {
                let bytes = resp.bytes().await?;
                if !current_is_hls && bytes.is_empty() {
                    attempts += 1;
                    if attempts >= BLOCK_RETRIES {
                        anyhow::bail!("stream returned empty progressive chunk at block {idx}");
                    }
                    tokio::time::sleep(Duration::from_millis(300 * u64::from(attempts))).await;
                    continue;
                }
                if current_is_hls {
                    return Ok(Bytes::from(hls::strip_mpeg_ts_if_needed(bytes.to_vec())));
                }
                return Ok(bytes);
            }
            Ok(resp) if resp.status() == reqwest::StatusCode::FORBIDDEN => {
                // Serialize 403 refreshes across concurrent workers: if a sibling worker already
                // rotated the source while our request was in flight, retry with the fresh URL.
                let mut count = refresh_lock.lock().await;
                if source.read().await.1 != req_gen {
                    continue;
                }
                if *count < 2 {
                    *count += 1;
                    let use_hls = current_is_hls || *count >= 2;
                    if let Ok(next_media) = (refresh)(use_hls).await {
                        let compatible = match (&current, &next_media) {
                            (
                                StreamMedia::Progressive {
                                    size: s1, opus: o1, ..
                                },
                                StreamMedia::Progressive {
                                    size: s2, opus: o2, ..
                                },
                            ) => s1 == s2 && o1 == o2,
                            (
                                StreamMedia::Hls { segments: s1, .. },
                                StreamMedia::Hls { segments: s2, .. },
                            ) => s1.len() == s2.len(),
                            _ => false,
                        };
                        if !compatible && idx > 0 {
                            anyhow::bail!("progressive stream truncated; restart via fallback");
                        }
                        *source.write().await = (next_media, req_gen + 1);
                        continue;
                    }
                }
                anyhow::bail!("audio stream returned HTTP 403 Forbidden");
            }
            Ok(resp) => {
                attempts += 1;
                if attempts >= BLOCK_RETRIES {
                    anyhow::bail!("stream HTTP error {}", resp.status());
                }
            }
            Err(err) => {
                attempts += 1;
                if attempts >= BLOCK_RETRIES {
                    return Err(err.into());
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(300 * u64::from(attempts))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::io::MediaSourceStream;

    fn dummy_buffer(blocks: Vec<Option<Bytes>>, total_bytes: u64) -> Arc<BufferedMedia> {
        let len = blocks.len();
        Arc::new(BufferedMedia {
            shared: Mutex::new(SharedState {
                blocks,
                in_flight: vec![false; len],
                hls_offsets: None,
                total_bytes: Some(total_bytes),
                want_block: 0,
                readers: 1,
                next_reader_id: 1,
                reader_blocks: Vec::new(),
                windowed: false,
                cancelled: false,
                finished: false,
                error: None,
            }),
            notify: Condvar::new(),
        })
    }

    #[test]
    fn cancelled_reader_never_returns_interrupted_and_exits_read_exact() {
        let media = dummy_buffer(vec![None; 2], 64 * 1024);
        let mut reader = media.open_reader();
        media.cancel();

        let mut buf = [0u8; 16];
        let err = reader.read_exact(&mut buf).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(media.stream_error(), None);

        // Also ensure Symphonia's MediaSourceStream exits immediately instead of spinning.
        let mut mss = MediaSourceStream::new(Box::new(media.open_reader()), Default::default());
        let sym_err = symphonia::core::io::ReadBytes::read_u32(&mut mss).unwrap_err();
        assert_ne!(sym_err.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn short_progressive_block_returns_eof_instead_of_hanging() {
        let media = dummy_buffer(vec![Some(Bytes::from_static(b"abcd"))], 1024);
        let mut reader = media.open_reader();
        let mut buf = [0u8; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 4);
        assert_eq!(&buf[..4], b"abcd");
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }
}
