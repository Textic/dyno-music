//! Native Rust playback coordinator, queue manager, and InnerTube `/next` parser.
//!
//! Replaces the hidden YouTube Music WebView + injected DOM bridge completely: keeps exact
//! `PlayerState`, `QueueEntry[]`, `player://state`, `player://queue`, OS media controls, Discord
//! Rich Presence, and Developer WebSocket API contracts intact.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::audio_buffer::{BufferedMedia, RefreshFn};
use crate::audio_engine::{AudioCmd, AudioEvent, AudioHandle};
use crate::bridge::emit_ui;
use crate::commands::PlayerCommand;
use crate::js_solver::JsSolver;
use crate::opus_decoder::open_decoder;
use crate::settings;
use crate::state::{Artist, Hub, LikeStatus, PlayerState, PlayerStatus, RepeatMode, Track};
use crate::stream_resolver::{resolve_audio, StreamMedia};
use crate::ytm_api::{self, http_client};
use crate::{discord, media, tray};

const PLAYBACK_FILE: &str = "playback.json";
const PREV_RESTART_THRESHOLD_SEC: f64 = 3.0;
const ANDROID_VR_VERSION: &str = "1.73.21";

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
    pub thumbnail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    pub selected: bool,
}

#[derive(Debug, Clone)]
struct QueueTrack {
    video_id: String,
    title: String,
    artists_text: String,
    artist_links: Vec<MediaLink>,
    album: Option<MediaLink>,
    thumbnail: String,
    duration_text: Option<String>,
    duration_sec: f64,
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
            thumbnail: (!self.thumbnail.is_empty()).then(|| upsize_thumbnail(&self.thumbnail, 120)),
            duration: self.duration_text.clone(),
            selected,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct SavedPlayback {
    volume: f64,
    muted: bool,
}

impl Default for SavedPlayback {
    fn default() -> Self {
        Self {
            volume: 100.0,
            muted: false,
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
    current_playlist_id: Option<String>,
    override_duration_sec: Option<f64>,
    last_track_video_id: Option<String>,
}

pub struct NativePlayer {
    app: AppHandle,
    audio: Arc<AudioHandle>,
    solver: Arc<JsSolver>,
    persist_path: Option<PathBuf>,
    state: Mutex<CoordinatorState>,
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

    let solver = Arc::new(JsSolver::new(data_dir));
    let controller = Arc::new(NativePlayer {
        app: app.clone(),
        audio,
        solver,
        persist_path,
        state: Mutex::new(CoordinatorState {
            queue: Vec::new(),
            current_index: None,
            status: PlayerStatus::Idle,
            volume: saved.volume.clamp(0.0, 100.0),
            muted: saved.muted,
            repeat: RepeatMode::None,
            shuffle: false,
            like_status: LikeStatus::Indifferent,
            generation: 0,
            active_media: None,
            current_playlist_id: None,
            override_duration_sec: None,
            last_track_video_id: None,
        }),
    });

    // Seed Hub::player with persisted volume/mute immediately.
    controller.publish_state(true);

    // Handle audio engine completion / device error events.
    let evt_ctrl = Arc::clone(&controller);
    std::thread::Builder::new()
        .name("dyno-player-events".into())
        .spawn(move || {
            while let Ok(evt) = evt_rx.recv() {
                evt_ctrl.on_audio_event(evt);
            }
        })
        .expect("failed to spawn audio event loop");

    // Periodic position reporter while playing (every 1s so SeekBar/lyrics/Discord/SMTC stay fresh).
    let tick_ctrl = Arc::clone(&controller);
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(900));
        loop {
            interval.tick().await;
            let playing = {
                let st = tick_ctrl.state.lock().unwrap();
                matches!(st.status, PlayerStatus::Playing | PlayerStatus::Buffering)
            };
            if playing {
                tick_ctrl.publish_state(false);
            }
        }
    });

    app.manage(Arc::clone(&controller));
    controller
}

impl NativePlayer {
    pub fn dispatch(self: &Arc<Self>, cmd: PlayerCommand) {
        let this = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            this.handle_command(cmd).await;
        });
    }

    async fn handle_command(self: &Arc<Self>, cmd: PlayerCommand) {
        match cmd {
            PlayerCommand::Play => {
                let need_start = {
                    let mut st = self.state.lock().unwrap();
                    if st.status == PlayerStatus::Paused {
                        st.status = PlayerStatus::Playing;
                        self.audio.send(AudioCmd::Resume);
                        None
                    } else if matches!(st.status, PlayerStatus::Idle | PlayerStatus::Ended) {
                        st.current_index
                    } else {
                        None
                    }
                };
                if let Some(idx) = need_start {
                    self.start_index(idx).await;
                } else {
                    self.publish_state(true);
                }
            }
            PlayerCommand::Pause => {
                {
                    let mut st = self.state.lock().unwrap();
                    if matches!(st.status, PlayerStatus::Playing | PlayerStatus::Buffering) {
                        st.status = PlayerStatus::Paused;
                        self.audio.send(AudioCmd::Pause);
                    }
                }
                self.publish_state(true);
            }
            PlayerCommand::Toggle => {
                enum Action {
                    Pause,
                    Resume,
                    Start(usize),
                    None,
                }
                let action = {
                    let mut st = self.state.lock().unwrap();
                    match st.status {
                        PlayerStatus::Playing | PlayerStatus::Buffering => {
                            st.status = PlayerStatus::Paused;
                            Action::Pause
                        }
                        PlayerStatus::Paused => {
                            st.status = PlayerStatus::Playing;
                            Action::Resume
                        }
                        PlayerStatus::Idle | PlayerStatus::Ended => match st.current_index {
                            Some(idx) => Action::Start(idx),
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
                    Action::Start(idx) => self.start_index(idx).await,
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
                    let generation = self.state.lock().unwrap().generation;
                    self.audio.send(AudioCmd::Seek {
                        generation,
                        position: Duration::ZERO,
                    });
                    self.publish_state(true);
                }
            }
            PlayerCommand::Seek { position_sec } => {
                let generation = self.state.lock().unwrap().generation;
                let clamped = position_sec.max(0.0);
                self.audio.send(AudioCmd::Seek {
                    generation,
                    position: Duration::from_secs_f64(clamped),
                });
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
                }
                self.publish_state(true);
            }
            PlayerCommand::Shuffle => {
                let should_emit_queue = {
                    let mut st = self.state.lock().unwrap();
                    st.shuffle = !st.shuffle;
                    if st.shuffle && st.queue.len() > 2 {
                        shuffle_upcoming(&mut st);
                        true
                    } else {
                        false
                    }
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
            } => {
                self.watch(video_id, playlist_id, params).await;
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

    async fn watch(self: &Arc<Self>, video_id: Option<String>, playlist_id: Option<String>, params: Option<String>) {
        match fetch_next_queue(&self.app, video_id.as_deref(), playlist_id.as_deref(), params.as_deref()).await {
            Ok((mut tracks, mut selected_idx, initial_like)) => {
                if tracks.is_empty() {
                    emit_ui(&self.app, "player://log", json!({ "level": "warn", "message": "Queue was empty" }));
                    return;
                }
                if let Some(ref vid) = video_id
                    && let Some(found) = tracks.iter().position(|t| t.video_id == *vid)
                {
                    selected_idx = found;
                }
                let shuffle_requested = params.is_some();
                {
                    let mut st = self.state.lock().unwrap();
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
            self.watch(video_id, playlist_id, None).await;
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

    async fn start_index(self: &Arc<Self>, idx: usize) {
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
            if st.last_track_video_id.as_deref() != Some(item.video_id.as_str()) {
                st.like_status = LikeStatus::Indifferent;
                st.last_track_video_id = Some(item.video_id.clone());
            }
            (item, generation)
        };

        self.audio.send(AudioCmd::Stop);
        self.publish_queue();
        self.publish_state(true);

        // Refresh like status in background if signed in (or use cached `/next` status).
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

        let quality = settings::current(&self.app).audio_quality;
        let resolved = match resolve_audio(&track_info.video_id, quality, &self.solver, false).await {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("Could not play \"{}\": {err}", track_info.title);
                eprintln!("[player] {msg}");
                emit_ui(&self.app, "player://log", json!({ "level": "error", "message": msg }));
                let mut st = self.state.lock().unwrap();
                if st.generation == generation {
                    st.status = PlayerStatus::Paused;
                }
                drop(st);
                self.publish_state(true);
                return;
            }
        };

        if self.state.lock().unwrap().generation != generation {
            return;
        }

        let opus = matches!(resolved.media, StreamMedia::Progressive { opus: true, .. });
        let duration_ms = resolved.duration_ms;
        let loudness_db = resolved.loudness_db;

        let solver_ref = Arc::clone(&self.solver);
        let vid_ref = track_info.video_id.clone();
        let refresh: RefreshFn = Arc::new(move |prefer_hls| {
            let s = Arc::clone(&solver_ref);
            let v = vid_ref.clone();
            Box::pin(async move {
                resolve_audio(&v, quality, &s, prefer_hls)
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
            if duration_ms > 0 && st.queue.get(idx).is_some_and(|t| t.duration_sec <= 0.0) {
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
                let mut st = self.state.lock().unwrap();
                if st.generation == generation {
                    st.status = PlayerStatus::Paused;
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
        }
        self.audio.send(AudioCmd::Start {
            generation,
            decoder,
            loudness_db,
        });
        self.publish_state(true);
    }

    fn on_audio_event(self: &Arc<Self>, evt: AudioEvent) {
        match evt {
            AudioEvent::Finished { generation } => {
                let matches_active = self.state.lock().unwrap().generation == generation;
                if !matches_active {
                    return;
                }
                let this = Arc::clone(self);
                tauri::async_runtime::spawn(async move {
                    this.advance(false).await;
                });
            }
            AudioEvent::Error(err) => {
                emit_ui(&self.app, "player://log", json!({ "level": "error", "message": err }));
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
        let saved = SavedPlayback {
            volume: st.volume,
            muted: st.muted,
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
                                                                        }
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
        assert_eq!(tracks[0].duration_sec, 200.0);
    }
}
