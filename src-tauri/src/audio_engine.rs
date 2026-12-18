//! Dedicated audio engine thread owning the OS output sink and `rodio::Player`.
//!
//! Keeps lock-free playback timestamps so position queries never block on audio mutexes and emits
//! `Finished` / `Error` events back to the playback coordinator when a track ends naturally.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use rodio::cpal::traits::{DeviceTrait, HostTrait};
use rodio::cpal::{self, DeviceId};
use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player};

use crate::opus_decoder::TrackDecoder;

pub enum AudioCmd {
    Start {
        generation: u64,
        decoder: TrackDecoder,
        loudness_db: Option<f32>,
        initial_position: Option<Duration>,
        reopen_output: bool,
    },
    Seek {
        generation: u64,
        position: Duration,
    },
    Pause,
    Resume,
    Stop,
    SetVolume(f32),
    SetMuted(bool),
}

pub enum AudioEvent {
    Finished { generation: u64, position_sec: f64 },
    /// Playback remained stuck with zero progress while unpaused (e.g. WASAPI device invalidated
    /// after sleep/device switch or expired stream); coordinator should reopen output & resume.
    Stalled { generation: u64, position_sec: f64 },
    /// The OS default output device changed (e.g. headphones plugged in / Bluetooth connected);
    /// coordinator should seamlessly move playback to the new default device at `position_sec`.
    DeviceChanged { generation: u64, position_sec: f64 },
    Error(String),
}

struct OutputSlot {
    sink: MixerDeviceSink,
    player: Player,
    device_id: Option<DeviceId>,
}

pub struct AudioHandle {
    cmd_tx: Sender<AudioCmd>,
    position_anchor_ms: AtomicU64,
    sampled_instant_ms: AtomicU64,
    playing: AtomicBool,
    generation: AtomicU64,
    epoch: Instant,
}

impl AudioHandle {
    pub fn spawn() -> (Arc<Self>, Receiver<AudioEvent>) {
        let (cmd_tx, cmd_rx) = unbounded();
        let (evt_tx, evt_rx) = unbounded();
        let handle = Arc::new(Self {
            cmd_tx,
            position_anchor_ms: AtomicU64::new(0),
            sampled_instant_ms: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            epoch: Instant::now(),
        });

        let engine = Arc::clone(&handle);
        std::thread::Builder::new()
            .name("dyno-audio".into())
            .spawn(move || run_audio_thread(engine, cmd_rx, evt_tx))
            .expect("failed to spawn audio thread");

        (handle, evt_rx)
    }

    pub fn send(&self, cmd: AudioCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn current_position_sec(&self) -> f64 {
        let base = self.position_anchor_ms.load(Ordering::Relaxed);
        if !self.playing.load(Ordering::Relaxed) {
            return base as f64 / 1000.0;
        }
        let sampled = self.sampled_instant_ms.load(Ordering::Relaxed);
        let now = self.now_ms();
        // Bound interpolation so a stalled output device never makes the UI clock drift ahead and snap back.
        let elapsed = now.saturating_sub(sampled).min(350);
        (base + elapsed) as f64 / 1000.0
    }

    pub fn set_position_hint(&self, pos_sec: f64) {
        let ms = (pos_sec.max(0.0) * 1000.0) as u64;
        self.sync_clock(ms, false);
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn sync_clock(&self, pos_ms: u64, playing: bool) {
        self.position_anchor_ms.store(pos_ms, Ordering::Relaxed);
        self.sampled_instant_ms.store(self.now_ms(), Ordering::Relaxed);
        self.playing.store(playing, Ordering::Relaxed);
    }
}

/// Converts UI volume (0..=100) + YouTube track loudness offset into linear rodio gain.
fn compute_gain(volume_pct: f32, muted: bool, loudness_db: Option<f32>) -> f32 {
    if muted || volume_pct <= 0.0 {
        return 0.0;
    }
    let norm = (volume_pct / 100.0).clamp(0.0, 1.0);
    // Smooth perceptual curve matching human hearing across 0–100%.
    let perceptual = norm * norm;
    let replay_gain = match loudness_db {
        Some(db) => {
            // Normalize tracks louder than -14 LUFS down so loudness stays consistent.
            let adj_db = (-db).clamp(-12.0, 6.0);
            10f32.powf(adj_db / 20.0)
        }
        None => 1.0,
    };
    (perceptual * replay_gain).clamp(0.0, 1.5)
}

fn default_output_device_id() -> Option<DeviceId> {
    cpal::default_host()
        .default_output_device()
        .and_then(|dev| dev.id().ok())
}

fn device_changed(opened: &Option<DeviceId>, current: &Option<DeviceId>) -> bool {
    match (opened, current) {
        (Some(a), Some(b)) => a != b,
        (None, Some(_)) => true,
        _ => false,
    }
}

fn open_output() -> anyhow::Result<OutputSlot> {
    let device_id = default_output_device_id();
    let mut sink =
        DeviceSinkBuilder::open_default_sink().map_err(|e| anyhow::anyhow!("audio output unavailable: {e}"))?;
    sink.log_on_drop(false);
    let player = Player::connect_new(sink.mixer());
    Ok(OutputSlot {
        sink,
        player,
        device_id,
    })
}

fn run_audio_thread(engine: Arc<AudioHandle>, cmd_rx: Receiver<AudioCmd>, evt_tx: Sender<AudioEvent>) {
    const STALL_TIMEOUT: Duration = Duration::from_millis(1200);
    const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(1);

    let mut output: Option<OutputSlot> = None;
    let mut volume_pct: f32 = 100.0;
    let mut muted = false;
    let mut loudness_db: Option<f32> = None;
    let mut active_gen: u64 = 0;
    let mut has_track = false;
    let mut last_pos_ms: u64 = 0;
    let mut last_progress_at = Instant::now();
    let mut last_device_check = Instant::now();

    let apply_volume = |slot: &Option<OutputSlot>, vol: f32, is_muted: bool, ldb: Option<f32>| {
        if let Some(out) = slot {
            out.player.set_volume(compute_gain(vol, is_muted, ldb));
        }
    };

    loop {
        let timeout = if engine.is_playing() {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(250)
        };

        match cmd_rx.recv_timeout(timeout) {
            Ok(cmd) => match cmd {
                AudioCmd::Start {
                    generation,
                    decoder,
                    loudness_db: track_loudness,
                    initial_position,
                    reopen_output,
                } => {
                    let current_dev = default_output_device_id();
                    if reopen_output
                        || output
                            .as_ref()
                            .is_some_and(|slot| device_changed(&slot.device_id, &current_dev))
                    {
                        output = None;
                    }
                    if output.is_none() {
                        match open_output() {
                            Ok(slot) => output = Some(slot),
                            Err(err) => {
                                let _ = evt_tx.send(AudioEvent::Error(err.to_string()));
                                continue;
                            }
                        }
                    }
                    last_device_check = Instant::now();
                    active_gen = generation;
                    engine.generation.store(generation, Ordering::Relaxed);
                    loudness_db = track_loudness;
                    has_track = true;

                    let mut start_ms = 0u64;
                    if let Some(ref mut slot) = output {
                        slot.player.stop();
                        slot.player = Player::connect_new(slot.sink.mixer());
                        slot.player.set_volume(compute_gain(volume_pct, muted, loudness_db));
                        slot.player.pause();
                        slot.player.append(decoder);
                        if let Some(pos) = initial_position
                            && pos > Duration::ZERO
                        {
                            if let Err(err) = slot.player.try_seek(pos) {
                                eprintln!("[audio] initial seek failed: {err}");
                            } else {
                                start_ms = pos.as_millis() as u64;
                            }
                        }
                        slot.player.play();
                    }
                    last_pos_ms = start_ms;
                    last_progress_at = Instant::now();
                    engine.sync_clock(start_ms, true);
                }
                AudioCmd::Seek { generation, position } => {
                    if !has_track || generation != active_gen {
                        continue;
                    }
                    if let Some(ref slot) = output {
                        match slot.player.try_seek(position) {
                            Ok(()) => {
                                let pos_ms = position.as_millis() as u64;
                                last_pos_ms = pos_ms;
                                last_progress_at = Instant::now();
                                engine.sync_clock(pos_ms, !slot.player.is_paused());
                            }
                            Err(err) => {
                                eprintln!("[audio] seek failed: {err}");
                            }
                        }
                    }
                }
                AudioCmd::Pause => {
                    if let Some(ref slot) = output {
                        slot.player.pause();
                        let pos_ms = slot.player.get_pos().as_millis() as u64;
                        last_pos_ms = pos_ms;
                        engine.sync_clock(pos_ms, false);
                    } else {
                        engine.sync_clock(engine.position_anchor_ms.load(Ordering::Relaxed), false);
                    }
                }
                AudioCmd::Resume => {
                    if has_track
                        && let Some(ref slot) = output
                    {
                        let pos_ms = slot.player.get_pos().as_millis() as u64;
                        let current_dev = default_output_device_id();
                        last_device_check = Instant::now();
                        if device_changed(&slot.device_id, &current_dev) {
                            // Default output changed while paused (e.g. headphones plugged in):
                            // switch straight to the new device instead of playing on the old one.
                            has_track = false;
                            output = None;
                            last_pos_ms = pos_ms;
                            engine.sync_clock(pos_ms, false);
                            let _ = evt_tx.send(AudioEvent::DeviceChanged {
                                generation: active_gen,
                                position_sec: pos_ms as f64 / 1000.0,
                            });
                        } else {
                            slot.player.play();
                            last_pos_ms = pos_ms;
                            last_progress_at = Instant::now();
                            engine.sync_clock(pos_ms, true);
                        }
                    } else {
                        let pos_ms = engine.position_anchor_ms.load(Ordering::Relaxed);
                        engine.sync_clock(pos_ms, false);
                        let _ = evt_tx.send(AudioEvent::Stalled {
                            generation: active_gen,
                            position_sec: pos_ms as f64 / 1000.0,
                        });
                    }
                }
                AudioCmd::Stop => {
                    has_track = false;
                    if let Some(ref mut slot) = output {
                        slot.player.stop();
                        slot.player = Player::connect_new(slot.sink.mixer());
                    }
                    last_pos_ms = 0;
                    engine.sync_clock(0, false);
                }
                AudioCmd::SetVolume(vol) => {
                    volume_pct = vol.clamp(0.0, 100.0);
                    apply_volume(&output, volume_pct, muted, loudness_db);
                }
                AudioCmd::SetMuted(m) => {
                    muted = m;
                    apply_volume(&output, volume_pct, muted, loudness_db);
                }
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if has_track {
            enum PendingIssue {
                None,
                Stalled(u64),
                DeviceChanged(u64),
            }
            let mut issue = PendingIssue::None;
            if let Some(ref slot) = output {
                if slot.player.empty() {
                    let ended_sec = last_pos_ms as f64 / 1000.0;
                    has_track = false;
                    engine.sync_clock(0, false);
                    let _ = evt_tx.send(AudioEvent::Finished {
                        generation: active_gen,
                        position_sec: ended_sec,
                    });
                } else if !slot.player.is_paused() {
                    let pos_ms = slot.player.get_pos().as_millis() as u64;
                    if last_device_check.elapsed() >= DEVICE_POLL_INTERVAL {
                        last_device_check = Instant::now();
                        let current_dev = default_output_device_id();
                        if device_changed(&slot.device_id, &current_dev) {
                            issue = PendingIssue::DeviceChanged(pos_ms);
                        }
                    }
                    if matches!(issue, PendingIssue::None) {
                        if pos_ms != last_pos_ms {
                            last_pos_ms = pos_ms;
                            last_progress_at = Instant::now();
                            engine.sync_clock(pos_ms, true);
                        } else if last_progress_at.elapsed() >= STALL_TIMEOUT {
                            issue = PendingIssue::Stalled(pos_ms);
                        }
                    }
                }
            }
            match issue {
                PendingIssue::None => {}
                PendingIssue::DeviceChanged(pos_ms) => {
                    has_track = false;
                    output = None;
                    last_pos_ms = pos_ms;
                    engine.sync_clock(pos_ms, false);
                    let _ = evt_tx.send(AudioEvent::DeviceChanged {
                        generation: active_gen,
                        position_sec: pos_ms as f64 / 1000.0,
                    });
                }
                PendingIssue::Stalled(pos_ms) => {
                    // Drop the dead OS audio sink so the coordinator's recovery reopens the current default device.
                    has_track = false;
                    output = None;
                    engine.sync_clock(pos_ms, false);
                    let _ = evt_tx.send(AudioEvent::Stalled {
                        generation: active_gen,
                        position_sec: pos_ms as f64 / 1000.0,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_changed_handles_transitions_safely() {
        let a = Some(DeviceId(cpal::default_host().id(), "monitor".into()));
        let b = Some(DeviceId(cpal::default_host().id(), "headphones".into()));
        assert!(!device_changed(&a, &a));
        assert!(device_changed(&a, &b));
        assert!(device_changed(&None, &b));
        // Momentarily missing default device while OS switches endpoints must not trigger churn.
        assert!(!device_changed(&a, &None));
        assert!(!device_changed(&None, &None));
    }
}
