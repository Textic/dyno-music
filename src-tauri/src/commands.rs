use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager, State};

use crate::auth;
use crate::bridge::emit_ui;
use crate::discord;
use crate::media;
use crate::native_player::NativePlayer;
use crate::settings::{self, Settings, SettingsStore};
use crate::shortcuts::{self, ShortcutAction};
use crate::state::{Hub, LikeStatus, PlayerState, SessionInfo};

/// InnerTube endpoints the UI may reach directly through Rust.
const ALLOWED_ENDPOINTS: &[&str] = &[
    "search",
    "browse",
    "next",
    "player",
    "music/get_search_suggestions",
    "like/like",
    "like/dislike",
    "like/removelike",
    "browse/edit_playlist",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeedLink {
    pub name: String,
    #[serde(default)]
    pub browse_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeedTrack {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub artists: Vec<SeedLink>,
    #[serde(default)]
    pub album: Option<SeedLink>,
    #[serde(default)]
    pub year: Option<String>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub duration: Option<String>,
}

/// Mirrors `PlayerCommand` in src/shared/types.ts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum PlayerCommand {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Seek { position_sec: f64 },
    Volume { value: f64 },
    Mute { muted: bool },
    Watch {
        video_id: Option<String>,
        playlist_id: Option<String>,
        params: Option<String>,
        #[serde(default)]
        seed: Option<Box<SeedTrack>>,
    },
    Repeat,
    Shuffle,
    Like { status: LikeStatus },
    QueuePlay { index: u32 },
    QueueMove { from: u32, to: u32 },
    QueueRemove { index: u32 },
    QueueAdd {
        video_id: Option<String>,
        playlist_id: Option<String>,
        next: bool,
    },
}

/// Runs a playback or queue command natively in Rust. Also used by tray, shortcuts, media keys, and WebSocket API.
pub fn send_command(app: &AppHandle, cmd: &PlayerCommand) -> Result<(), String> {
    let player = app
        .try_state::<Arc<NativePlayer>>()
        .ok_or("native player is not initialized")?;
    player.dispatch(cmd.clone());
    Ok(())
}

#[tauri::command]
pub fn player_cmd(app: AppHandle, cmd: PlayerCommand) -> Result<(), String> {
    send_command(&app, &cmd)
}

#[tauri::command]
pub async fn ytm_api(
    app: AppHandle,
    endpoint: String,
    body: Value,
    client: Option<String>,
) -> Result<Value, String> {
    if !ALLOWED_ENDPOINTS.contains(&endpoint.as_str()) {
        return Err(format!("endpoint not allowed: {endpoint}"));
    }
    // Only the Android client is allowed here: timed lyrics endpoint requires it.
    if client.as_deref().is_some_and(|c| c != "android") {
        return Err(format!("client not allowed: {client:?}"));
    }
    crate::ytm_api::call(Some(&app), &endpoint, body, client.as_deref()).await
}

/// Opens Google's sign-in in a temporary window; resolves once cookies are saved and closes it.
#[tauri::command]
pub async fn sign_in(app: AppHandle, hub: State<'_, Hub>) -> Result<(), String> {
    auth::sign_in(&app, &hub).await
}

/// Kept for API compatibility; there is no hidden YouTube Music WebView anymore.
#[tauri::command]
pub fn show_player() -> Result<(), String> {
    Ok(())
}

/// Swaps the main window for the mini player.
/// Async because creating a window from a sync command deadlocks the main thread on Windows.
#[tauri::command]
pub async fn open_mini_player(app: AppHandle) -> Result<(), String> {
    crate::mini::open(&app).map_err(|e| e.to_string())
}

/// Closes the mini player and brings the main window back.
#[tauri::command]
pub fn close_mini_player(app: AppHandle) {
    crate::mini::close(&app);
}

/// Kept for API compatibility; there is no hidden YouTube Music WebView anymore.
#[tauri::command]
pub fn hide_player() -> Result<(), String> {
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    session: Option<SessionInfo>,
    state: PlayerState,
    queue: Value,
}

#[tauri::command]
pub fn get_settings(store: State<'_, SettingsStore>) -> Settings {
    store.0.lock().unwrap().clone()
}

/// Saves and applies the settings, then notifies windows.
#[tauri::command]
pub async fn set_settings(app: AppHandle, store: State<'_, SettingsStore>, mut settings: Settings) -> Result<(), String> {
    settings.shortcuts = shortcuts::complete(settings.shortcuts);
    settings::complete_api_token(&mut settings);
    settings::save(&app, &settings)?;
    *store.0.lock().unwrap() = settings.clone();

    let handle = app.clone();
    let media_controls = settings.media_controls;
    app.run_on_main_thread(move || media::set_enabled(&handle, media_controls))
        .map_err(|e| e.to_string())?;
    discord::set_enabled(&app, settings.discord_presence);

    let mut errors = Vec::new();
    let shortcut_errors = shortcuts::apply(&app, &settings);
    if !shortcut_errors.is_empty() {
        errors.push(format!("Some global shortcuts could not be set: {}", shortcut_errors.join("; ")));
    }
    if let Err(err) = crate::api::apply(&app, &settings) {
        errors.push(err);
    }
    emit_ui(&app, "settings://changed", &settings);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join(". "))
    }
}

/// Whether the developer API runs, on which port, and how many apps are connected.
#[tauri::command]
pub fn api_status(app: AppHandle) -> crate::api::ApiStatus {
    crate::api::status(&app)
}

/// Runs a shortcut's action from a key press in a Dyno Music window.
#[tauri::command]
pub async fn run_shortcut(app: AppHandle, action: ShortcutAction) {
    shortcuts::run(&app, action);
}

/// Forgets the saved Google session and emits signed-out session state immediately.
#[tauri::command]
pub fn sign_out(app: AppHandle, hub: State<'_, Hub>) -> Result<(), String> {
    auth::sign_out(&app, &hub)
}

/// UI messages, printed so `tauri dev` shows frontend logs.
#[tauri::command]
pub fn ui_log(level: String, message: String) {
    eprintln!("[ui:{level}] {message}");
}

/// Current state for a window that has just loaded and missed earlier events.
#[tauri::command]
pub fn get_snapshot(hub: State<'_, Hub>) -> Snapshot {
    Snapshot {
        session: hub.session.lock().unwrap().clone(),
        state: hub.player.lock().unwrap().clone(),
        queue: hub.queue.lock().unwrap().clone(),
    }
}
