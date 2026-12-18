//! Native Rust playback coordinator, queue manager, and InnerTube `/next` parser.
//!
//! Replaces the hidden YouTube Music WebView + injected DOM bridge completely: keeps exact
//! `PlayerState`, `QueueEntry[]`, `player://state`, `player://queue`, OS media controls, Discord
//! Rich Presence, and Developer WebSocket API contracts intact.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::audio_buffer::{BufferedMedia, RefreshFn};
use crate::audio_engine::{AudioCmd, AudioEvent, AudioHandle};
use crate::bridge::emit_ui;
use crate::commands::{PlayerCommand, SeedTrack};
use crate::js_solver::JsSolver;
use crate::opus_decoder::open_decoder;
use crate::settings::{self, AudioQuality};
use crate::state::{Artist, Hub, LikeStatus, PlayerState, PlayerStatus, RepeatMode, Track};
use crate::stream_resolver::{resolve_audio, ResolvedStream, StreamMedia};
use crate::ytm_api::{self, http_client};
use crate::{discord, media, tray};

const PLAYBACK_FILE: &str = "playback.json";
const PREV_RESTART_THRESHOLD_SEC: f64 = 3.0;
const ANDROID_VR_VERSION: &str = "1.73.21";
const STREAM_CACHE_TTL: Duration = Duration::from_secs(20 * 60);
const MAX_STREAM_CACHE: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MediaLink {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browse_id: Option<String>,
}

/// Mirrors `QueueEntry` in `src/shared/innertube/model.ts`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueEntry {
    pub index: u32,
    pub video_id: String,
    pub title: String,
    pub artists: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artist_links: Vec<MediaLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<MediaLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct QueueTrack {
    video_id: String,
    title: String,
    artists_text: String,
    artist_links: Vec<MediaLink>,
    album: Option<MediaLink>,
    year: Option<String>,
    thumbnail: String,
    duration_text: Option<String>,
    duration_sec: f64,
}

impl Default for QueueTrack {
    fn default() -> Self {
        Self {
            video_id: String::new(),
            title: String::new(),
            artists_text: String::new(),
            artist_links: Vec::new(),
            album: None,
            year: None,
            thumbnail: String::new(),
            duration_text: None,
            duration_sec: 0.0,
        }
    }
}

impl QueueTrack {
    fn to_track(&self) -> Track {
        let artists = if self.artist_links.is_empty() {
            if self.artists_text.is_empty() {
                Vec::new()
            } else {
                vec![Artist {
                    name: self.artists_text.clone(),
                    id: None,
                }]
            }
        } else {
            self.artist_links
                .iter()
                .map(|a| Artist {
                    name: a.name.clone(),
                    id: a.browse_id.clone(),
                })
                .collect()
        };

        Track {
            video_id: self.video_id.clone(),
            title: self.title.clone(),
            artists,
            album: self.album.as_ref().map(|a| a.name.clone()),
            year: self.year.clone(),
            thumbnail: upsize_thumbnail(&self.thumbnail, 544),
            duration_sec: self.duration_sec,
        }
    }

    fn to_queue_entry(&self, index: usize, selected: bool) -> QueueEntry {
        QueueEntry {
            index: index as u32,
            video_id: self.video_id.clone(),
            title: self.title.clone(),
            artists: self.artists_text.clone(),
            artist_links: self.artist_links.clone(),
            album: self.album.clone(),
            year: self.year.clone(),
            thumbnail: (!self.thumbnail.is_empty()).then(|| upsize_thumbnail(&self.thumbnail, 120)),
            duration: self.duration_text.clone(),
            selected,
        }
    }

    fn from_seed(video_id: String, seed: SeedTrack) -> Self {
        let artists_text = if !seed.artists.is_empty() {
            seed.artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            seed.subtitle.clone().unwrap_or_default()
        };
        let artist_links = seed
            .artists
            .into_iter()
            .map(|a| MediaLink {
                name: a.name,
                browse_id: a.browse_id,
            })
            .collect();
        let album = seed.album.map(|a| MediaLink {
            name: a.name,
            browse_id: a.browse_id,
        });
        let year = seed.year.filter(|y| is_valid_year(y));
        let duration_sec = seed.duration.as_deref().map(parse_duration_text).unwrap_or(0.0);
        Self {
            video_id,
            title: seed.title,
            artists_text,
            artist_links,
            album,
            year,
            thumbnail: seed.thumbnail.unwrap_or_default(),
            duration_text: seed.duration,
            duration_sec,
        }
    }
}

#[derive(Clone)]
struct CachedStream {
    stream: ResolvedStream,
    cached_at: Instant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SavedPlayback {
    volume: f64,
    muted: bool,
    repeat: RepeatMode,
    shuffle: bool,
    queue: Vec<QueueTrack>,
    current_index: Option<usize>,
    position_sec: f64,
    playlist_id: Option<String>,
}

impl Default for SavedPlayback {
    fn default() -> Self {
        Self {
            volume: 100.0,
            muted: false,
            repeat: RepeatMode::None,
            shuffle: false,
            queue: Vec::new(),
            current_index: None,
            position_sec: 0.0,
            playlist_id: None,
        }
    }
}

struct CoordinatorState {
    queue: Vec<QueueTrack>,
    current_index: Option<usize>,
    status: PlayerStatus,
    volume: f64,
    muted: bool,
    repeat: RepeatMode,
    shuffle: bool,
    like_status: LikeStatus,
    generation: u64,
    active_media: Option<Arc<BufferedMedia>>,
    active_opus: bool,
    active_duration_ms: u64,
    active_loudness_db: Option<f32>,
    current_playlist_id: Option<String>,
    override_duration_sec: Option<f64>,
    last_track_video_id: Option<String>,
    /// True once `AudioCmd::Start` has loaded the active track into the audio engine.
    audio_loaded: bool,
    /// Position to resume from when `audio_loaded` is false (e.g. restored session or post-error).
    restored_position_sec: Option<f64>,
    stall_recovery_count: u8,
    last_stall_at: Option<Instant>,
}

pub struct NativePlayer {
    app: AppHandle,
    audio: Arc<AudioHandle>,
    solver: Arc<JsSolver>,
    persist_path: Option<PathBuf>,
    state: Mutex<CoordinatorState>,
    stream_cache: Mutex<HashMap<(String, u8, bool), CachedStream>>,
}

fn quality_key(quality: AudioQuality) -> u8 {
    match quality {
        AudioQuality::Auto => 0,
        AudioQuality::Low => 1,
        AudioQuality::Normal => 2,
        AudioQuality::High => 3,
    }
}

pub fn init(app: &AppHandle) -> Arc<NativePlayer> {
    let data_dir = app
        .path()
        .app_local_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("dyno-music"));
    let _ = fs::create_dir_all(&data_dir);
    let persist_path = Some(data_dir.join(PLAYBACK_FILE));
    let saved: SavedPlayback = persist_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();

    let (audio, evt_rx) = AudioHandle::spawn();
    audio.send(AudioCmd::SetVolume(saved.volume as f32));
    audio.send(AudioCmd::SetMuted(saved.muted));

    let restored_index = if saved.queue.is_empty() {
        None
    } else {
        Some(saved.current_index.filter(|&i| i < saved.queue.len()).unwrap_or(0))
    };
    let restored_track = restored_index.and_then(|i| saved.queue.get(i));
    let restored_pos = restored_track.map(|t| {
        let pos = saved.position_sec.max(0.0);
        if t.duration_sec > 2.0 && pos >= t.duration_sec - 2.0 {
            0.0
        } else {
            pos
        }
    });
    let restored_video_id = restored_track.map(|t| t.video_id.clone());
    if let Some(pos) = restored_pos {
        audio.set_position_hint(pos);
    }

    let solver = Arc::new(JsSolver::new(data_dir));
    let controller = Arc::new(NativePlayer {
        app: app.clone(),
        audio,
        solver,
        persist_path,
        state: Mutex::new(CoordinatorState {
            queue: saved.queue,
            current_index: restored_index,
            status: if restored_index.is_some() {
                PlayerStatus::Paused
            } else {
                PlayerStatus::Idle
            },
            volume: saved.volume.clamp(0.0, 100.0),
            muted: saved.muted,
            repeat: saved.repeat,
            shuffle: saved.shuffle,
            like_status: LikeStatus::Indifferent,
            generation: 0,
            active_media: None,
            active_opus: false,
            active_duration_ms: 0,
            active_loudness_db: None,
            current_playlist_id: saved.playlist_id,
            override_duration_sec: None,
            last_track_video_id: restored_video_id.clone(),
            audio_loaded: false,
            restored_position_sec: restored_pos,
            stall_recovery_count: 0,
            last_stall_at: None,
        }),
        stream_cache: Mutex::new(HashMap::new()),
    });

    // Seed Hub::queue and Hub::player immediately so the UI never flashes "Nothing playing".
    controller.publish_queue();
    controller.publish_state(true);

    // Pre-warm TLS connections, visitorData, and the restored track's stream/like status.
    // Only pre-warm the QuickJS solver when High quality is selected while signed in; other
    // modes resolve directly via IOS_PRODUCER without spinning up JS preprocessing on startup.
    let warm_solver = Arc::clone(&controller.solver);
    let warm_ctrl = Arc::clone(&controller);
    tauri::async_runtime::spawn(async move {
        let _ = ytm_api::current_visitor_data().await;
        let quality = settings::current(&warm_ctrl.app).audio_quality;
        if ytm_api::current_session().is_some() && quality == AudioQuality::High {
            let _ = warm_solver.player().await;
        }
        if let Some(vid) = restored_video_id {
            let _ = warm_ctrl.resolve_cached(&vid, quality, false).await;
            if let Ok(status) = fetch_like_status(&warm_ctrl.app, &vid).await {
                let mut st = warm_ctrl.state.lock().unwrap();
                if st.generation == 0 && st.last_track_video_id.as_deref() == Some(vid.as_str()) {
                    st.like_status = status;
                    drop(st);
                    warm_ctrl.publish_state(true);
                }
            }
        }
    });

    // Handle audio engine completion / stall / device error events.
    let evt_ctrl = Arc::clone(&controller);
    std::thread::Builder::new()
        .name("dyno-player-events".into())
        .spawn(move || {
            while let Ok(evt) = evt_rx.recv() {
                evt_ctrl.on_audio_event(evt);
            }
        })
        .expect("failed to spawn audio event loop");

    // Periodic position reporter while playing (every 900ms) + periodic persistence (~9s).
    let tick_ctrl = Arc::clone(&controller);
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(900));
        let mut ticks = 0u32;
        loop {
            interval.tick().await;
            let playing = {
                let st = tick_ctrl.state.lock().unwrap();
                matches!(st.status, PlayerStatus::Playing | PlayerStatus::Buffering)
            };
            if playing {
                tick_ctrl.publish_state(false);
                ticks = ticks.wrapping_add(1);
                if ticks.is_multiple_of(10) {
                    tick_ctrl.persist_now();
                }
            }
        }
    });

    app.manage(Arc::clone(&controller));
    controller
}

impl NativePlayer {
    pub fn persist_now(&self) {
        let st = self.state.lock().unwrap();
        self.save_playback(&st);
    }

    pub fn dispatch(self: &Arc<Self>, cmd: PlayerCommand) {
        let this = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            this.handle_command(cmd).await;
        });
    }

    async fn handle_command(self: &Arc<Self>, cmd: PlayerCommand) {
        match cmd {
            PlayerCommand::Play => {
                let start_req = {
                    let mut st = self.state.lock().unwrap();
                    if st.status == PlayerStatus::Paused {
                        if st.audio_loaded {
                            st.status = PlayerStatus::Playing;
                            self.audio.send(AudioCmd::Resume);
                            None
                        } else {
                            st.current_index.map(|idx| (idx, st.restored_position_sec))
                        }
                    } else if matches!(st.status, PlayerStatus::Idle | PlayerStatus::Ended) {
                        st.current_index.map(|idx| (idx, None))
                    } else {
                        None
                    }
                };
                if let Some((idx, resume_pos)) = start_req {
                    self.start_index_at(idx, resume_pos, false, false).await;
                } else {
                    self.publish_state(true);
                }
            }
            PlayerCommand::Pause => {
                {
                    let mut st = self.state.lock().unwrap();
                    if matches!(st.status, PlayerStatus::Playing | PlayerStatus::Buffering) {
                        st.status = PlayerStatus::Paused;
                        st.restored_position_sec = Some(self.audio.current_position_sec());
                        self.audio.send(AudioCmd::Pause);
                        self.save_playback(&st);
                    }
                }
                self.publish_state(true);
            }
            PlayerCommand::Toggle => {
                enum Action {
                    Pause,
                    Resume,
                    Start(usize, Option<f64>),
                    None,
                }
                let action = {
                    let mut st = self.state.lock().unwrap();
                    match st.status {
                        PlayerStatus::Playing | PlayerStatus::Buffering => {
                            st.status = PlayerStatus::Paused;
                            st.restored_position_sec = Some(self.audio.current_position_sec());
                            self.save_playback(&st);
                            Action::Pause
                        }
                        PlayerStatus::Paused => {
                            if st.audio_loaded {
                                st.status = PlayerStatus::Playing;
                                Action::Resume
                            } else if let Some(idx) = st.current_index {
                                Action::Start(idx, st.restored_position_sec)
                            } else {
                                Action::None
                            }
                        }
                        PlayerStatus::Idle | PlayerStatus::Ended => match st.current_index {
                            Some(idx) => Action::Start(idx, None),
                            None => Action::None,
                        },
                    }
                };
                match action {
                    Action::Pause => {
                        self.audio.send(AudioCmd::Pause);
                        self.publish_state(true);
                    }
                    Action::Resume => {
                        self.audio.send(AudioCmd::Resume);
                        self.publish_state(true);
                    }
                    Action::Start(idx, resume_pos) => self.start_index_at(idx, resume_pos, false, false).await,
                    Action::None => {}
                }
            }
            PlayerCommand::Next => {
                self.advance(true).await;
            }
            PlayerCommand::Previous => {
                let pos = self.audio.current_position_sec();
                let target_idx = {
                    let st = self.state.lock().unwrap();
                    if pos > PREV_RESTART_THRESHOLD_SEC && st.current_index.is_some() {
                        None
                    } else if let Some(cur) = st.current_index {
                        if cur > 0 {
                            Some(cur - 1)
                        } else if st.repeat == RepeatMode::All && !st.queue.is_empty() {
                            Some(st.queue.len() - 1)
                        } else {
                            Some(0)
                        }
                    } else {
                        None
                    }
                };
                if let Some(idx) = target_idx {
                    self.start_index(idx).await;
                } else {
                    let (generation, audio_loaded) = {
                        let mut st = self.state.lock().unwrap();
                        if !st.audio_loaded {
                            st.restored_position_sec = Some(0.0);
                            self.audio.set_position_hint(0.0);
                            self.save_playback(&st);
                        }
                        (st.generation, st.audio_loaded)
                    };
                    if audio_loaded {
                        self.audio.send(AudioCmd::Seek {
                            generation,
                            position: Duration::ZERO,
                        });
                    }
                    self.publish_state(true);
                }
            }
            PlayerCommand::Seek { position_sec } => {
                let clamped = position_sec.max(0.0);
                let (generation, audio_loaded) = {
                    let mut st = self.state.lock().unwrap();
                    st.restored_position_sec = Some(clamped);
                    if !st.audio_loaded {
                        self.audio.set_position_hint(clamped);
                    }
                    self.save_playback(&st);
                    (st.generation, st.audio_loaded)
                };
                if audio_loaded {
                    self.audio.send(AudioCmd::Seek {
                        generation,
                        position: Duration::from_secs_f64(clamped),
                    });
                }
                self.publish_state(true);
            }
            PlayerCommand::Volume { value } => {
                let vol = value.clamp(0.0, 100.0);
                {
                    let mut st = self.state.lock().unwrap();
                    st.volume = vol;
                    self.save_playback(&st);
                }
                self.audio.send(AudioCmd::SetVolume(vol as f32));
                self.publish_state(true);
            }
            PlayerCommand::Mute { muted } => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.muted = muted;
                    self.save_playback(&st);
                }
                self.audio.send(AudioCmd::SetMuted(muted));
                self.publish_state(true);
            }
            PlayerCommand::Repeat => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.repeat = match st.repeat {
                        RepeatMode::None => RepeatMode::All,
                        RepeatMode::All => RepeatMode::One,
                        RepeatMode::One => RepeatMode::None,
                    };
                    self.save_playback(&st);
                }
                self.publish_state(true);
            }
            PlayerCommand::Shuffle => {
                let should_emit_queue = {
                    let mut st = self.state.lock().unwrap();
                    st.shuffle = !st.shuffle;
                    let changed = if st.shuffle && st.queue.len() > 2 {
                        shuffle_upcoming(&mut st);
                        true
                    } else {
                        false
                    };
                    self.save_playback(&st);
                    changed
                };
                if should_emit_queue {
                    self.publish_queue();
                }
                self.publish_state(true);
            }
            PlayerCommand::Like { status } => {
                let video_id = {
                    let mut st = self.state.lock().unwrap();
                    st.like_status = status;
                    st.current_index
                        .and_then(|i| st.queue.get(i))
                        .map(|t| t.video_id.clone())
                };
                self.publish_state(true);
                if let Some(vid) = video_id
                    && ytm_api::current_session().is_some()
                {
                    let endpoint = match status {
                        LikeStatus::Like => "like/like",
                        LikeStatus::Dislike => "like/dislike",
                        LikeStatus::Indifferent => "like/removelike",
                    };
                    if let Err(err) = ytm_api::call(Some(&self.app), endpoint, json!({ "target": { "videoId": vid } }), None).await {
                        eprintln!("[player] failed to rate {vid}: {err}");
                    }
                }
            }
            PlayerCommand::Watch {
                video_id,
                playlist_id,
                params,
                seed,
            } => {
                self.watch(video_id, playlist_id, params, seed.map(|b| *b)).await;
            }
            PlayerCommand::QueuePlay { index } => {
                let len = self.state.lock().unwrap().queue.len();
                if (index as usize) < len {
                    self.start_index(index as usize).await;
                }
            }
            PlayerCommand::QueueMove { from, to } => {
                let moved = {
                    let mut st = self.state.lock().unwrap();
                    let from_idx = from as usize;
                    let to_idx = to as usize;
                    if from_idx < st.queue.len() && to_idx < st.queue.len() && from_idx != to_idx {
                        let item = st.queue.remove(from_idx);
                        st.queue.insert(to_idx, item);
                        if let Some(cur) = st.current_index {
                            st.current_index = Some(if cur == from_idx {
                                to_idx
                            } else if from_idx < cur && cur <= to_idx {
                                cur - 1
                            } else if to_idx <= cur && cur < from_idx {
                                cur + 1
                            } else {
                                cur
                            });
                        }
                        true
                    } else {
                        false
                    }
                };
                if moved {
                    self.persist_now();
                    self.publish_queue();
                }
            }
            PlayerCommand::QueueRemove { index } => {
                let removed = {
                    let mut st = self.state.lock().unwrap();
                    let idx = index as usize;
                    if idx < st.queue.len() && st.current_index != Some(idx) {
                        st.queue.remove(idx);
                        if let Some(cur) = st.current_index
                            && idx < cur
                        {
                            st.current_index = Some(cur - 1);
                        }
                        true
                    } else {
                        false
                    }
                };
                if removed {
                    self.persist_now();
                    self.publish_queue();
                }
            }
            PlayerCommand::QueueAdd {
                video_id,
                playlist_id,
                next,
            } => {
                self.queue_add(video_id, playlist_id, next).await;
            }
        }
    }

    async fn watch(
        self: &Arc<Self>,
        video_id: Option<String>,
        playlist_id: Option<String>,
        params: Option<String>,
        seed: Option<SeedTrack>,
    ) {
        if let Some(vid) = video_id {
            let watch_gen = {
                let mut st = self.state.lock().unwrap();
                if let Some(prev) = st.active_media.take() {
                    prev.cancel();
                }
                st.generation += 1;
                let watch_gen = st.generation;
                st.status = PlayerStatus::Buffering;
                st.current_playlist_id = playlist_id.clone();
                st.override_duration_sec = None;
                st.shuffle = false;
                st.audio_loaded = false;
                st.restored_position_sec = None;
                st.stall_recovery_count = 0;
                let seed_track = seed.map(|s| QueueTrack::from_seed(vid.clone(), s));
                if let Some(ref st_seed) = seed_track {
                    st.queue = vec![st_seed.clone()];
                    st.current_index = Some(0);
                }
                if st.last_track_video_id.as_deref() != Some(vid.as_str()) {
                    st.like_status = LikeStatus::Indifferent;
                    st.last_track_video_id = Some(vid.clone());
                }
                (watch_gen, seed_track)
            };
            let (watch_gen, seed_track) = watch_gen;

            self.audio.send(AudioCmd::Stop);
            self.publish_queue();
            self.publish_state(true);

            let shuffle_requested = params.is_some();
            let app_ref = self.app.clone();
            let vid_for_next = vid.clone();
            let playlist_for_next = playlist_id.clone();
            let params_for_next = params;
            let this_for_next = Arc::clone(self);

            let queue_fut = async move {
                match fetch_next_queue(
                    &app_ref,
                    Some(&vid_for_next),
                    playlist_for_next.as_deref(),
                    params_for_next.as_deref(),
                )
                .await
                {
                    Ok((mut tracks, mut selected_idx, initial_like)) => {
                        if tracks.is_empty() {
                            return;
                        }
                        if let Some(found) = tracks.iter().position(|t| t.video_id == vid_for_next) {
                            selected_idx = found;
                        }
                        // Preserve album link and release year from the clicked UI item if /next omitted them.
                        if let (Some(seed_t), Some(selected_track)) = (&seed_track, tracks.get_mut(selected_idx))
                            && selected_track.video_id == seed_t.video_id
                        {
                            if selected_track.album.is_none() {
                                selected_track.album = seed_t.album.clone();
                            }
                            if selected_track.year.is_none() {
                                selected_track.year = seed_t.year.clone();
                            }
                        }
                        let should_pre_resolve;
                        {
                            let mut st = this_for_next.state.lock().unwrap();
                            if st.generation != watch_gen {
                                return;
                            }
                            if shuffle_requested && tracks.len() > 2 {
                                st.shuffle = true;
                                let first = tracks.remove(selected_idx);
                                pseudo_shuffle(&mut tracks);
                                tracks.insert(0, first);
                                selected_idx = 0;
                            }
                            st.queue = tracks;
                            st.current_index = Some(selected_idx);
                            if initial_like != LikeStatus::Indifferent {
                                st.like_status = initial_like;
                            }
                            this_for_next.save_playback(&st);
                            should_pre_resolve = st.status == PlayerStatus::Playing;
                        }
                        this_for_next.publish_queue();
                        this_for_next.publish_state(true);
                        if should_pre_resolve {
                            this_for_next.pre_resolve_following(watch_gen);
                        }
                    }
                    Err(err) => {
                        emit_ui(
                            &app_ref,
                            "player://log",
                            json!({ "level": "warn", "message": format!("Could not load queue: {err}") }),
                        );
                    }
                }
            };

            let play_fut = self.load_and_play(watch_gen, vid, None, false, false);
            tokio::join!(queue_fut, play_fut);
            return;
        }

        // Playlist/album start without a known `videoId` (e.g. direct `OLAK5uy_` play).
        let watch_gen = {
            let mut st = self.state.lock().unwrap();
            if let Some(prev) = st.active_media.take() {
                prev.cancel();
            }
            st.generation += 1;
            st.status = PlayerStatus::Buffering;
            st.override_duration_sec = None;
            st.audio_loaded = false;
            st.restored_position_sec = None;
            st.stall_recovery_count = 0;
            st.generation
        };
        self.audio.send(AudioCmd::Stop);
        self.publish_state(true);

        match fetch_next_queue(&self.app, None, playlist_id.as_deref(), params.as_deref()).await {
            Ok((mut tracks, mut selected_idx, initial_like)) => {
                if tracks.is_empty() {
                    emit_ui(&self.app, "player://log", json!({ "level": "warn", "message": "Queue was empty" }));
                    return;
                }
                let shuffle_requested = params.is_some();
                {
                    let mut st = self.state.lock().unwrap();
                    if st.generation != watch_gen {
                        return;
                    }
                    if shuffle_requested && tracks.len() > 2 {
                        st.shuffle = true;
                        let first = tracks.remove(selected_idx);
                        pseudo_shuffle(&mut tracks);
                        tracks.insert(0, first);
                        selected_idx = 0;
                    }
                    st.queue = tracks;
                    st.current_index = Some(selected_idx);
                    st.current_playlist_id = playlist_id;
                    st.like_status = initial_like;
                }
                self.publish_queue();
                self.start_index(selected_idx).await;
            }
            Err(err) => {
                emit_ui(
                    &self.app,
                    "player://log",
                    json!({ "level": "error", "message": format!("Could not load track: {err}") }),
                );
            }
        }
    }

    async fn queue_add(self: &Arc<Self>, video_id: Option<String>, playlist_id: Option<String>, next: bool) {
        let has_current = self.state.lock().unwrap().current_index.is_some();
        if !has_current {
            self.watch(video_id, playlist_id, None, None).await;
            return;
        }
        match fetch_next_queue(&self.app, video_id.as_deref(), playlist_id.as_deref(), None).await {
            Ok((mut items, _, _)) => {
                if video_id.is_some() && !items.is_empty() {
                    // Adding a single song inserts only that track instead of an entire auto-generated radio.
                    items.truncate(1);
                }
                if items.is_empty() {
                    return;
                }
                {
                    let mut st = self.state.lock().unwrap();
                    let insert_at = if next {
                        st.current_index.map(|i| i + 1).unwrap_or(st.queue.len())
                    } else {
                        st.queue.len()
                    };
                    st.queue.splice(insert_at..insert_at, items);
                    self.save_playback(&st);
                }
                self.publish_queue();
            }
            Err(err) => {
                emit_ui(
                    &self.app,
                    "player://log",
                    json!({ "level": "error", "message": format!("Could not add to queue: {err}") }),
                );
            }
        }
    }

    async fn resolve_cached(
        &self,
        video_id: &str,
        quality: AudioQuality,
        prefer_hls: bool,
    ) -> anyhow::Result<ResolvedStream> {
        let signed_in = ytm_api::current_session().is_some();
        let key = (video_id.to_string(), quality_key(quality), signed_in);
        if prefer_hls {
            self.stream_cache.lock().unwrap().remove(&key);
        } else {
            let hit = self
                .stream_cache
                .lock()
                .unwrap()
                .get(&key)
                .filter(|c| c.cached_at.elapsed() < STREAM_CACHE_TTL)
                .map(|c| c.stream.clone());
            if let Some(stream) = hit {
                return Ok(stream);
            }
        }

        let resolved = resolve_audio(video_id, quality, &self.solver, prefer_hls).await?;
        if !prefer_hls {
            let mut cache = self.stream_cache.lock().unwrap();
            if cache.len() >= MAX_STREAM_CACHE {
                cache.retain(|_, v| v.cached_at.elapsed() < STREAM_CACHE_TTL);
                if cache.len() >= MAX_STREAM_CACHE
                    && let Some(oldest_key) = cache
                        .iter()
                        .min_by_key(|(_, v)| v.cached_at)
                        .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest_key);
                }
            }
            cache.insert(
                key,
                CachedStream {
                    stream: resolved.clone(),
                    cached_at: Instant::now(),
                },
            );
        }
        Ok(resolved)
    }

    fn invalidate_stream_cache(&self, video_id: &str) {
        self.stream_cache.lock().unwrap().retain(|(vid, _, _), _| vid != video_id);
    }

    fn pre_resolve_following(self: &Arc<Self>, generation: u64) {
        let next_vid = {
            let st = self.state.lock().unwrap();
            if st.generation != generation {
                return;
            }
            st.current_index
                .and_then(|i| st.queue.get(i + 1))
                .map(|t| t.video_id.clone())
        };
        let Some(vid) = next_vid else { return };
        let quality = settings::current(&self.app).audio_quality;
        let this = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let _ = this.resolve_cached(&vid, quality, false).await;
        });
    }

    async fn start_index(self: &Arc<Self>, idx: usize) {
        self.start_index_at(idx, None, false, false).await;
    }

    async fn start_index_at(
        self: &Arc<Self>,
        idx: usize,
        resume_pos_sec: Option<f64>,
        reopen_output: bool,
        prefer_hls: bool,
    ) {
        let initial_pos = resume_pos_sec.filter(|&p| p > 0.25).map(Duration::from_secs_f64);
        let (track_info, generation) = {
            let mut st = self.state.lock().unwrap();
            let Some(item) = st.queue.get(idx).cloned() else { return };
            if let Some(prev) = st.active_media.take() {
                prev.cancel();
            }
            st.generation += 1;
            let generation = st.generation;
            st.current_index = Some(idx);
            st.status = PlayerStatus::Buffering;
            st.override_duration_sec = None;
            st.audio_loaded = false;
            st.restored_position_sec = resume_pos_sec;
            if !reopen_output && !prefer_hls {
                st.stall_recovery_count = 0;
            }
            if st.last_track_video_id.as_deref() != Some(item.video_id.as_str()) {
                st.like_status = LikeStatus::Indifferent;
                st.last_track_video_id = Some(item.video_id.clone());
            }
            self.save_playback(&st);
            (item, generation)
        };

        self.audio.send(AudioCmd::Stop);
        if let Some(pos) = resume_pos_sec {
            self.audio.set_position_hint(pos);
        }
        self.publish_queue();
        self.publish_state(true);

        // Refresh like status in background when advancing tracks in queue.
        let like_app = self.app.clone();
        let like_vid = track_info.video_id.clone();
        let like_self = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            if let Ok(status) = fetch_like_status(&like_app, &like_vid).await {
                let mut st = like_self.state.lock().unwrap();
                if st.generation == generation {
                    st.like_status = status;
                    drop(st);
                    like_self.publish_state(true);
                }
            }
        });

        self.load_and_play(generation, track_info.video_id, initial_pos, reopen_output, prefer_hls)
            .await;
    }

    async fn load_and_play(
        self: &Arc<Self>,
        generation: u64,
        video_id: String,
        initial_position: Option<Duration>,
        reopen_output: bool,
        prefer_hls: bool,
    ) {
        let quality = settings::current(&self.app).audio_quality;
        let resolved = match self.resolve_cached(&video_id, quality, prefer_hls).await {
            Ok(s) => s,
            Err(err) => {
                let title = {
                    let st = self.state.lock().unwrap();
                    st.current_index
                        .and_then(|i| st.queue.get(i))
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| video_id.clone())
                };
                let msg = format!("Could not play \"{title}\": {err}");
                eprintln!("[player] {msg}");
                emit_ui(&self.app, "player://log", json!({ "level": "error", "message": msg }));
                let mut st = self.state.lock().unwrap();
                if st.generation == generation {
                    st.status = PlayerStatus::Paused;
                    drop(st);
                    self.publish_state(true);
                }
                return;
            }
        };

        if self.state.lock().unwrap().generation != generation {
            return;
        }

        let opus = matches!(resolved.media, StreamMedia::Progressive { opus: true, .. });
        let duration_ms = resolved.duration_ms;
        let loudness_db = resolved.loudness_db;

        let this_ref = Arc::clone(self);
        let vid_ref = video_id.clone();
        let refresh: RefreshFn = Arc::new(move |prefer_hls| {
            let p = Arc::clone(&this_ref);
            let v = vid_ref.clone();
            Box::pin(async move {
                p.invalidate_stream_cache(&v);
                p.resolve_cached(&v, quality, prefer_hls)
                    .await
                    .map(|r| r.media)
            })
        });

        let rt = tauri::async_runtime::handle().inner().clone();
        let buffer = BufferedMedia::spawn(&rt, resolved.media, refresh);
        {
            let mut st = self.state.lock().unwrap();
            if st.generation != generation {
                buffer.cancel();
                return;
            }
            st.active_media = Some(Arc::clone(&buffer));
            st.active_opus = opus;
            st.active_duration_ms = duration_ms;
            st.active_loudness_db = loudness_db;
            if duration_ms > 0
                && st
                    .current_index
                    .and_then(|i| st.queue.get(i))
                    .is_some_and(|t| t.duration_sec <= 0.0)
            {
                st.override_duration_sec = Some(duration_ms as f64 / 1000.0);
            }
        }

        let buf_for_decode = Arc::clone(&buffer);
        let decoder_res = tokio::task::spawn_blocking(move || open_decoder(&buf_for_decode, opus, duration_ms)).await;
        let decoder = match decoder_res {
            Ok(Ok(d)) => d,
            Ok(Err(err)) => {
                let msg = format!("Audio decoder error: {err:#}");
                eprintln!("[player] {msg}");
                emit_ui(&self.app, "player://log", json!({ "level": "error", "message": msg }));
                buffer.cancel();
                self.invalidate_stream_cache(&video_id);
                let mut st = self.state.lock().unwrap();
                if st.generation == generation {
                    st.status = PlayerStatus::Paused;
                    st.audio_loaded = false;
                    drop(st);
                    self.publish_state(true);
                }
                return;
            }
            Err(err) => {
                eprintln!("[player] decoder task panicked: {err}");
                buffer.cancel();
                return;
            }
        };

        {
            let mut st = self.state.lock().unwrap();
            if st.generation != generation {
                buffer.cancel();
                return;
            }
            st.status = PlayerStatus::Playing;
            st.audio_loaded = true;
            st.restored_position_sec = None;
            self.save_playback(&st);
        }
        self.audio.send(AudioCmd::Start {
            generation,
            decoder,
            loudness_db,
            initial_position,
            reopen_output,
        });
        self.publish_state(true);
        self.pre_resolve_following(generation);
    }

    fn on_audio_event(self: &Arc<Self>, evt: AudioEvent) {
        match evt {
            AudioEvent::Finished {
                generation,
                position_sec,
            } => {
                enum EndAction {
                    Advance,
                    RecoverFallback {
                        idx: usize,
                        video_id: String,
                        err: String,
                    },
                    GiveUp(String),
                    Ignore,
                }
                let action = {
                    let mut st = self.state.lock().unwrap();
                    if st.generation != generation {
                        EndAction::Ignore
                    } else if let Some(err) = st.active_media.as_ref().and_then(|m| m.stream_error()) {
                        let recent = st.last_stall_at.is_some_and(|t| t.elapsed() < Duration::from_secs(15));
                        if !recent {
                            st.stall_recovery_count = 0;
                        }
                        if st.stall_recovery_count >= 2 {
                            st.status = PlayerStatus::Paused;
                            st.audio_loaded = false;
                            st.restored_position_sec = Some(position_sec);
                            self.save_playback(&st);
                            EndAction::GiveUp(err)
                        } else if let Some(idx) = st.current_index
                            && let Some(video_id) = st.queue.get(idx).map(|t| t.video_id.clone())
                        {
                            st.stall_recovery_count += 1;
                            st.last_stall_at = Some(Instant::now());
                            st.audio_loaded = false;
                            if let Some(prev) = st.active_media.take() {
                                prev.cancel();
                            }
                            EndAction::RecoverFallback { idx, video_id, err }
                        } else {
                            EndAction::GiveUp(err)
                        }
                    } else {
                        EndAction::Advance
                    }
                };
                match action {
                    EndAction::Advance => {
                        let this = Arc::clone(self);
                        tauri::async_runtime::spawn(async move {
                            this.advance(false).await;
                        });
                    }
                    EndAction::RecoverFallback { idx, video_id, err } => {
                        eprintln!("[player] stream failed mid-track at {position_sec:.1}s ({err}); retrying via HLS fallback");
                        self.invalidate_stream_cache(&video_id);
                        let this = Arc::clone(self);
                        tauri::async_runtime::spawn(async move {
                            this.start_index_at(idx, Some(position_sec), false, true).await;
                        });
                    }
                    EndAction::GiveUp(err) => {
                        emit_ui(
                            &self.app,
                            "player://log",
                            json!({ "level": "error", "message": format!("Audio stream failed: {err}") }),
                        );
                        self.publish_state(true);
                    }
                    EndAction::Ignore => {}
                }
            }
            AudioEvent::Stalled {
                generation,
                position_sec,
            } => {
                enum Recovery {
                    Restart {
                        idx: usize,
                        video_id: String,
                        pos: f64,
                        prefer_hls: bool,
                    },
                    GiveUp,
                    Ignore,
                }
                let recovery = {
                    let mut st = self.state.lock().unwrap();
                    if st.generation != generation || !matches!(st.status, PlayerStatus::Playing | PlayerStatus::Buffering) {
                        Recovery::Ignore
                    } else {
                        let recent = st.last_stall_at.is_some_and(|t| t.elapsed() < Duration::from_secs(15));
                        if !recent {
                            st.stall_recovery_count = 0;
                        }
                        if st.stall_recovery_count >= 2 {
                            st.status = PlayerStatus::Paused;
                            st.audio_loaded = false;
                            st.restored_position_sec = Some(position_sec);
                            self.save_playback(&st);
                            Recovery::GiveUp
                        } else if let Some(idx) = st.current_index
                            && let Some(video_id) = st.queue.get(idx).map(|t| t.video_id.clone())
                        {
                            let prefer_hls = st.active_media.as_ref().and_then(|m| m.stream_error()).is_some();
                            st.stall_recovery_count += 1;
                            st.last_stall_at = Some(Instant::now());
                            st.audio_loaded = false;
                            if let Some(prev) = st.active_media.take() {
                                prev.cancel();
                            }
                            Recovery::Restart {
                                idx,
                                video_id,
                                pos: position_sec,
                                prefer_hls,
                            }
                        } else {
                            Recovery::Ignore
                        }
                    }
                };
                match recovery {
                    Recovery::Restart {
                        idx,
                        video_id,
                        pos,
                        prefer_hls,
                    } => {
                        eprintln!("[player] audio stalled at {pos:.1}s; reopening output device and resuming");
                        self.invalidate_stream_cache(&video_id);
                        let this = Arc::clone(self);
                        tauri::async_runtime::spawn(async move {
                            this.start_index_at(idx, Some(pos), true, prefer_hls).await;
                        });
                    }
                    Recovery::GiveUp => {
                        emit_ui(
                            &self.app,
                            "player://log",
                            json!({ "level": "warn", "message": "Audio output stalled; paused playback" }),
                        );
                        self.publish_state(true);
                    }
                    Recovery::Ignore => {}
                }
            }
            AudioEvent::DeviceChanged {
                generation,
                position_sec,
            } => {
                let swap = {
                    let mut st = self.state.lock().unwrap();
                    if st.generation != generation
                        || !matches!(st.status, PlayerStatus::Playing | PlayerStatus::Buffering)
                    {
                        None
                    } else {
                        st.audio_loaded = false;
                        st.restored_position_sec = Some(position_sec);
                        Some((
                            st.current_index,
                            st.active_media.clone(),
                            st.active_opus,
                            st.active_duration_ms,
                            st.active_loudness_db,
                        ))
                    }
                };
                if let Some((idx, media_opt, opus, duration_ms, loudness_db)) = swap {
                    eprintln!("[player] default audio output changed at {position_sec:.1}s; switching device");
                    let this = Arc::clone(self);
                    tauri::async_runtime::spawn(async move {
                        this.hot_swap_output(
                            generation,
                            idx,
                            media_opt,
                            opus,
                            duration_ms,
                            loudness_db,
                            position_sec,
                        )
                        .await;
                    });
                }
            }
            AudioEvent::Error(err) => {
                emit_ui(&self.app, "player://log", json!({ "level": "error", "message": err }));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn hot_swap_output(
        self: &Arc<Self>,
        generation: u64,
        idx: Option<usize>,
        media_opt: Option<Arc<BufferedMedia>>,
        opus: bool,
        duration_ms: u64,
        loudness_db: Option<f32>,
        position_sec: f64,
    ) {
        // Fast path: reopen a decoder on the already-buffered RAM blocks (0 network requests).
        if let Some(buffer) = media_opt {
            let buf_for_decode = Arc::clone(&buffer);
            if let Ok(Ok(decoder)) =
                tokio::task::spawn_blocking(move || open_decoder(&buf_for_decode, opus, duration_ms)).await
            {
                let still_active = {
                    let mut st = self.state.lock().unwrap();
                    if st.generation == generation
                        && matches!(st.status, PlayerStatus::Playing | PlayerStatus::Buffering)
                    {
                        st.status = PlayerStatus::Playing;
                        st.audio_loaded = true;
                        st.restored_position_sec = None;
                        true
                    } else {
                        false
                    }
                };
                if still_active {
                    let initial_position = (position_sec > 0.25).then(|| Duration::from_secs_f64(position_sec));
                    self.audio.send(AudioCmd::Start {
                        generation,
                        decoder,
                        loudness_db,
                        initial_position,
                        reopen_output: true,
                    });
                    self.publish_state(true);
                    return;
                }
                return;
            }
        }

        // Fallback if the in-memory buffer could not be reopened (e.g. evicted window or cancelled).
        if let Some(i) = idx {
            let still_active = self.state.lock().unwrap().generation == generation;
            if still_active {
                self.start_index_at(i, Some(position_sec), true, false).await;
            }
        }
    }

    async fn advance(self: &Arc<Self>, manual: bool) {
        enum NextStep {
            Play(usize),
            End,
        }
        let step = {
            let mut st = self.state.lock().unwrap();
            let Some(cur) = st.current_index else { return };
            if !manual && st.repeat == RepeatMode::One {
                NextStep::Play(cur)
            } else if cur + 1 < st.queue.len() {
                NextStep::Play(cur + 1)
            } else if st.repeat == RepeatMode::All && !st.queue.is_empty() {
                NextStep::Play(0)
            } else {
                st.status = PlayerStatus::Ended;
                NextStep::End
            }
        };

        match step {
            NextStep::Play(idx) => self.start_index(idx).await,
            NextStep::End => self.publish_state(true),
        }
    }

    fn publish_queue(&self) {
        let entries: Vec<QueueEntry> = {
            let st = self.state.lock().unwrap();
            st.queue
                .iter()
                .enumerate()
                .map(|(i, item)| item.to_queue_entry(i, st.current_index == Some(i)))
                .collect()
        };
        let value = serde_json::to_value(&entries).unwrap_or_else(|_| json!([]));
        let hub = self.app.state::<Hub>();
        *hub.queue.lock().unwrap() = value.clone();
        emit_ui(&self.app, "player://queue", &value);
        crate::api::on_queue(&self.app, &value);
    }

    fn publish_state(&self, force: bool) {
        let state = {
            let st = self.state.lock().unwrap();
            let mut track = st.current_index.and_then(|i| st.queue.get(i)).map(QueueTrack::to_track);
            if let (Some(t), Some(dur)) = (&mut track, st.override_duration_sec)
                && t.duration_sec <= 0.0
            {
                t.duration_sec = dur;
            }
            let pos = if st.status == PlayerStatus::Ended {
                track.as_ref().map(|t| t.duration_sec).unwrap_or(0.0)
            } else if !st.audio_loaded {
                st.restored_position_sec.unwrap_or_else(|| self.audio.current_position_sec())
            } else {
                self.audio.current_position_sec()
            };
            PlayerState {
                status: st.status,
                track,
                position_sec: pos,
                volume: st.volume,
                muted: st.muted,
                is_ad: false,
                repeat: st.repeat,
                shuffle: st.shuffle,
                like_status: st.like_status,
            }
        };

        let hub = self.app.state::<Hub>();
        let track_changed = {
            let mut current = hub.player.lock().unwrap();
            if !force && *current == state {
                return;
            }
            let changed = current.track != state.track;
            *current = state.clone();
            changed
        };
        emit_ui(&self.app, "player://state", &state);
        tray::update(&self.app, &state);
        media::update(&self.app, &state, track_changed);
        discord::update(&self.app, &state);
        crate::api::on_state(&self.app, &state);
    }

    fn save_playback(&self, st: &CoordinatorState) {
        let Some(path) = &self.persist_path else { return };
        // Keep up to 100 entries centered around the active track so playback.json stays small.
        const MAX_SAVED_QUEUE: usize = 100;
        let (queue, current_index) = if st.queue.len() <= MAX_SAVED_QUEUE {
            (st.queue.clone(), st.current_index)
        } else {
            let cur = st.current_index.unwrap_or(0);
            let half = MAX_SAVED_QUEUE / 2;
            let start = cur.saturating_sub(half).min(st.queue.len() - MAX_SAVED_QUEUE);
            let end = (start + MAX_SAVED_QUEUE).min(st.queue.len());
            (st.queue[start..end].to_vec(), st.current_index.map(|i| i.saturating_sub(start)))
        };
        let position_sec = if !st.audio_loaded {
            st.restored_position_sec.unwrap_or(0.0)
        } else {
            self.audio.current_position_sec()
        };
        let saved = SavedPlayback {
            volume: st.volume,
            muted: st.muted,
            repeat: st.repeat,
            shuffle: st.shuffle,
            queue,
            current_index,
            position_sec,
            playlist_id: st.current_playlist_id.clone(),
        };
        if let Ok(raw) = serde_json::to_string_pretty(&saved) {
            let _ = fs::write(path, raw);
        }
    }
}

fn shuffle_upcoming(st: &mut CoordinatorState) {
    if let Some(cur) = st.current_index {
        let active = st.queue.remove(cur);
        pseudo_shuffle(&mut st.queue);
        st.queue.insert(0, active);
        st.current_index = Some(0);
    } else {
        pseudo_shuffle(&mut st.queue);
    }
}

fn pseudo_shuffle<T>(items: &mut [T]) {
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    for i in (1..items.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let j = (seed as usize) % (i + 1);
        items.swap(i, j);
    }
}

async fn fetch_like_status(app: &AppHandle, video_id: &str) -> anyhow::Result<LikeStatus> {
    if ytm_api::current_session().is_none() {
        return Ok(LikeStatus::Indifferent);
    }
    let resp = ytm_api::call(Some(app), "next", json!({ "videoId": video_id }), None)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    Ok(extract_like_status(&resp).unwrap_or(LikeStatus::Indifferent))
}

fn extract_like_status(val: &Value) -> Option<LikeStatus> {
    if let Some(s) = val.get("likeStatus").and_then(Value::as_str) {
        return Some(match s {
            "LIKE" => LikeStatus::Like,
            "DISLIKE" => LikeStatus::Dislike,
            _ => LikeStatus::Indifferent,
        });
    }
    match val {
        Value::Object(map) => {
            for v in map.values() {
                if let Some(found) = extract_like_status(v) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(extract_like_status),
        _ => None,
    }
}

async fn fetch_next_queue(
    app: &AppHandle,
    video_id: Option<&str>,
    playlist_id: Option<&str>,
    params: Option<&str>,
) -> anyhow::Result<(Vec<QueueTrack>, usize, LikeStatus)> {
    // Album playlists (`OLAK5uy_…`) yield album recordings via ANDROID_VR instead of music videos.
    let is_album_playlist = playlist_id.is_some_and(|p| p.starts_with("OLAK5uy_")) && video_id.is_none();
    let resp = if is_album_playlist {
        let pl = playlist_id.unwrap();
        let body = json!({
            "context": {
                "client": {
                    "clientName": "ANDROID_VR",
                    "clientVersion": ANDROID_VR_VERSION,
                    "deviceMake": "Pico",
                    "deviceModel": "A8110",
                    "osName": "Android",
                    "osVersion": "10",
                    "androidSdkVersion": 29,
                    "hl": "en",
                    "gl": "US",
                }
            },
            "playlistId": pl,
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        http_client()
            .post("https://youtubei.googleapis.com/youtubei/v1/next?prettyPrint=false")
            .header(
                reqwest::header::USER_AGENT,
                format!("com.google.android.apps.youtube.vr.pico/{ANDROID_VR_VERSION} (Linux; U; Android 10; A8110 Build/QKQ1) gzip"),
            )
            .header("X-YouTube-Client-Name", "28")
            .header("X-YouTube-Client-Version", ANDROID_VR_VERSION)
            .json(&body)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await?
    } else {
        let mut body = serde_json::Map::new();
        if let Some(v) = video_id {
            body.insert("videoId".into(), json!(v));
        }
        if let Some(p) = playlist_id {
            body.insert("playlistId".into(), json!(p));
        }
        if let Some(prm) = params {
            body.insert("params".into(), json!(prm));
        }
        body.insert("isAudioOnly".into(), json!(true));
        body.insert("enablePersistentPlaylistPanel".into(), json!(true));
        ytm_api::call(Some(app), "next", Value::Object(body), None)
            .await
            .map_err(|e| anyhow::anyhow!(e))?
    };

    let (tracks, selected) = parse_queue_from_next(&resp);
    let like = extract_like_status(&resp).unwrap_or(LikeStatus::Indifferent);
    Ok((tracks, selected, like))
}

fn text_of(node: &Value) -> String {
    if let Some(s) = node["simpleText"].as_str() {
        return s.to_string();
    }
    node["runs"]
        .as_array()
        .map(|runs| {
            runs.iter()
                .filter_map(|r| r["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn parse_duration_text(text: &str) -> f64 {
    let parts: Vec<u64> = text.trim().split(':').filter_map(|p| p.parse().ok()).collect();
    match parts.as_slice() {
        [m, s] => (m * 60 + s) as f64,
        [h, m, s] => (h * 3600 + m * 60 + s) as f64,
        _ => 0.0,
    }
}

fn upsize_thumbnail(url: &str, size: u32) -> String {
    if (url.contains("googleusercontent.com") || url.contains("ggpht.com"))
        && let Some(eq_idx) = url.rfind('=')
        && let Some(slash_idx) = url.rfind('/')
        && eq_idx > slash_idx
    {
        return format!("{}=w{size}-h{size}-l90-rj", &url[..eq_idx]);
    }
    url.to_string()
}

fn is_valid_year(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() == 4
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && trimmed
            .parse::<u16>()
            .is_ok_and(|y| (1900..=2099).contains(&y))
}

fn extract_year_in_runs(runs: &[Value]) -> Option<String> {
    for run in runs {
        if run.get("navigationEndpoint").is_some() {
            continue;
        }
        let text = run["text"].as_str().unwrap_or_default().trim();
        if is_valid_year(text) {
            return Some(text.to_string());
        }
    }
    None
}

fn parse_links_in_runs(runs: &[Value]) -> (Vec<MediaLink>, Option<MediaLink>) {
    let mut artists = Vec::new();
    let mut album = None;
    for run in runs {
        let name = run["text"].as_str().unwrap_or_default();
        let browse = &run["navigationEndpoint"]["browseEndpoint"];
        let browse_id = browse["browseId"].as_str().map(str::to_string);
        let page_type = browse["browseEndpointContextSupportedConfigs"]["browseEndpointContextMusicConfig"]["pageType"]
            .as_str()
            .unwrap_or_default();

        let is_artist = matches!(
            page_type,
            "MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_LIBRARY_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL"
        ) || (page_type.is_empty() && browse_id.as_deref().is_some_and(|id| id.starts_with("UC")));

        if is_artist && !name.is_empty() {
            artists.push(MediaLink {
                name: name.to_string(),
                browse_id,
            });
        } else if matches!(page_type, "MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK") && !name.is_empty() {
            album = Some(MediaLink {
                name: name.to_string(),
                browse_id,
            });
        }
    }
    (artists, album)
}

fn find_playlist_panel(val: &Value) -> Option<&Vec<Value>> {
    if let Some(contents) = val["playlistPanelRenderer"]["contents"].as_array() {
        return Some(contents);
    }
    // ANDROID_VR `/next` returns tracks directly inside `singleColumnWatchNextResults.playlist.playlist.contents`.
    if let Some(contents) = val["contents"].as_array()
        && contents.iter().any(|item| {
            item["playlistPanelVideoRenderer"].is_object()
                || item["playlistPanelVideoWrapperRenderer"].is_object()
        })
    {
        return Some(contents);
    }
    match val {
        Value::Object(map) => map.values().find_map(find_playlist_panel),
        Value::Array(arr) => arr.iter().find_map(find_playlist_panel),
        _ => None,
    }
}

fn parse_queue_from_next(resp: &Value) -> (Vec<QueueTrack>, usize) {
    let Some(contents) = find_playlist_panel(resp) else {
        return (Vec::new(), 0);
    };

    let mut tracks = Vec::new();
    let mut selected_idx = 0usize;

    for node in contents {
        let renderer = if node["playlistPanelVideoRenderer"].is_object() {
            &node["playlistPanelVideoRenderer"]
        } else if node["playlistPanelVideoWrapperRenderer"]["primaryRenderer"]["playlistPanelVideoRenderer"].is_object() {
            &node["playlistPanelVideoWrapperRenderer"]["primaryRenderer"]["playlistPanelVideoRenderer"]
        } else {
            continue;
        };

        let Some(video_id) = renderer["videoId"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };

        let long_runs = renderer["longBylineText"]["runs"].as_array().map(Vec::as_slice).unwrap_or_default();
        let short_runs = renderer["shortBylineText"]["runs"].as_array().map(Vec::as_slice).unwrap_or_default();
        let byline_runs = if !long_runs.is_empty() { long_runs } else { short_runs };
        let (artist_links, album) = parse_links_in_runs(byline_runs);
        let year = extract_year_in_runs(byline_runs);

        let artists_text = {
            let short = text_of(&renderer["shortBylineText"]);
            if !short.is_empty() {
                short
            } else {
                text_of(&renderer["longBylineText"])
            }
        };

        let thumbnail = renderer["thumbnail"]["thumbnails"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|t| t["url"].as_str())
            .unwrap_or_default()
            .to_string();

        let duration_text = {
            let d = text_of(&renderer["lengthText"]);
            (!d.is_empty()).then_some(d)
        };
        let duration_sec = duration_text.as_deref().map(parse_duration_text).unwrap_or(0.0);

        if renderer["selected"].as_bool() == Some(true) {
            selected_idx = tracks.len();
        }

        tracks.push(QueueTrack {
            video_id: video_id.to_string(),
            title: text_of(&renderer["title"]),
            artists_text,
            artist_links,
            album,
            year,
            thumbnail,
            duration_text,
            duration_sec,
        });
    }

    (tracks, selected_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_duration_formats() {
        assert_eq!(parse_duration_text("3:45"), 225.0);
        assert_eq!(parse_duration_text("1:02:03"), 3723.0);
        assert_eq!(parse_duration_text(""), 0.0);
    }

    #[test]
    fn parses_playlist_panel_queue_with_artist_links() {
        let mock = json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "content": {
                                        "musicQueueRenderer": {
                                            "content": {
                                                "playlistPanelRenderer": {
                                                    "contents": [
                                                        {
                                                            "playlistPanelVideoRenderer": {
                                                                "videoId": "abc123",
                                                                "title": { "runs": [{ "text": "Song One" }] },
                                                                "shortBylineText": { "runs": [{ "text": "Artist A" }] },
                                                                "longBylineText": {
                                                                    "runs": [
                                                                        {
                                                                            "text": "Artist A",
                                                                            "navigationEndpoint": {
                                                                                "browseEndpoint": { "browseId": "UCartist1" }
                                                                            }
                                                                        },
                                                                        { "text": " • " },
                                                                        {
                                                                            "text": "Album X",
                                                                            "navigationEndpoint": {
                                                                                "browseEndpoint": {
                                                                                    "browseId": "MPREalbum1",
                                                                                    "browseEndpointContextSupportedConfigs": {
                                                                                        "browseEndpointContextMusicConfig": {
                                                                                            "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                                                        }
                                                                                    }
                                                                                }
                                                                            }
                                                                        },
                                                                        { "text": " • " },
                                                                        { "text": "2013" }
                                                                    ]
                                                                },
                                                                "lengthText": { "runs": [{ "text": "3:20" }] },
                                                                "selected": true
                                                            }
                                                        }
                                                    ]
                                                }
                                            }
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }
            }
        });

        let (tracks, selected) = parse_queue_from_next(&mock);
        assert_eq!(selected, 0);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].video_id, "abc123");
        assert_eq!(tracks[0].artist_links.len(), 1);
        assert_eq!(tracks[0].artist_links[0].browse_id.as_deref(), Some("UCartist1"));
        assert_eq!(tracks[0].album.as_ref().and_then(|a| a.browse_id.as_deref()), Some("MPREalbum1"));
        assert_eq!(tracks[0].year.as_deref(), Some("2013"));
        assert_eq!(tracks[0].duration_sec, 200.0);
    }

    #[test]
    fn parses_android_vr_album_next_queue() {
        let mock = json!({
            "contents": {
                "singleColumnWatchNextResults": {
                    "playlist": {
                        "playlist": {
                            "contents": [
                                {
                                    "playlistPanelVideoRenderer": {
                                        "videoId": "vrTrack1",
                                        "title": { "runs": [{ "text": "Album Opener" }] },
                                        "shortBylineText": { "runs": [{ "text": "Composer" }] },
                                        "lengthText": { "runs": [{ "text": "4:05" }] },
                                        "selected": false
                                    }
                                },
                                {
                                    "playlistPanelVideoRenderer": {
                                        "videoId": "vrTrack2",
                                        "title": { "runs": [{ "text": "Second Track" }] },
                                        "shortBylineText": { "runs": [{ "text": "Composer" }] },
                                        "lengthText": { "runs": [{ "text": "2:10" }] }
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });

        let (tracks, selected) = parse_queue_from_next(&mock);
        assert_eq!(selected, 0);
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].video_id, "vrTrack1");
        assert_eq!(tracks[0].title, "Album Opener");
        assert_eq!(tracks[0].duration_sec, 245.0);
        assert_eq!(tracks[1].video_id, "vrTrack2");
    }

    #[test]
    fn deserializes_legacy_and_full_saved_playback() {
        let legacy: SavedPlayback = serde_json::from_str(r#"{"volume":65.0,"muted":true}"#).unwrap();
        assert_eq!(legacy.volume, 65.0);
        assert!(legacy.muted);
        assert!(legacy.queue.is_empty());
        assert_eq!(legacy.current_index, None);

        let full = SavedPlayback {
            volume: 80.0,
            muted: false,
            repeat: RepeatMode::All,
            shuffle: true,
            queue: vec![QueueTrack {
                video_id: "vid1".into(),
                title: "Track One".into(),
                artists_text: "Artist".into(),
                artist_links: vec![MediaLink {
                    name: "Artist".into(),
                    browse_id: Some("UC1".into()),
                }],
                album: Some(MediaLink {
                    name: "Album".into(),
                    browse_id: Some("MPRE1".into()),
                }),
                year: Some("2020".into()),
                thumbnail: "https://example.com/thumb.jpg".into(),
                duration_text: Some("3:10".into()),
                duration_sec: 190.0,
            }],
            current_index: Some(0),
            position_sec: 42.5,
            playlist_id: Some("PL123".into()),
        };
        let encoded = serde_json::to_string(&full).unwrap();
        let decoded: SavedPlayback = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.queue.len(), 1);
        assert_eq!(decoded.queue[0].year.as_deref(), Some("2020"));
        assert_eq!(decoded.current_index, Some(0));
        assert_eq!(decoded.position_sec, 42.5);
        assert_eq!(decoded.repeat, RepeatMode::All);
    }
}
