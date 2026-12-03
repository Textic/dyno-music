//! Targeted event emission to Dyno Music's own UI windows (`main` and `mini`).

use serde::Serialize;
use tauri::{AppHandle, Emitter, EventTarget};

use crate::mini::MINI_LABEL;
use crate::tray;

/// Sends an event to our own UI windows, excluding any temporary auth window.
pub fn emit_ui<S: Serialize + Clone>(app: &AppHandle, event: &str, payload: S) {
    let _ = app.emit_filter(event, payload, |target| match target {
        EventTarget::Window { label } | EventTarget::Webview { label } | EventTarget::WebviewWindow { label } => {
            label == tray::MAIN_WINDOW || label == MINI_LABEL
        }
        _ => false,
    });
}
