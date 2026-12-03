//! Google sign-in via a disposable on-demand WebView window and OS keyring persistence.
//!
//! No persistent YouTube Music browser window runs in the background: the sign-in WebView is
//! spawned only when the user clicks "Sign in", captures the session cookies, persists them in
//! the OS credential store (with a local fallback file), and destroys the window immediately.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::bridge::emit_ui;
use crate::state::{Hub, SessionInfo};

pub const YTM_ORIGIN: &str = "https://music.youtube.com";
pub const YTM_URL: &str = "https://music.youtube.com/";
const SIGN_IN_URL: &str =
    "https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fmusic.youtube.com%2F";

const AUTH_LABEL: &str = "auth";
/// Cookies YouTube Music signs authenticated requests with (`SAPISIDHASH`).
const AUTH_COOKIES: &[&str] = &["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"];
const KEYRING_SERVICE: &str = "dyno-music";
const KEYRING_USER: &str = "google-session";

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// WebView2 shares one browser environment per data directory, so every window must pass the
/// same browser arguments as `tauri.conf.json`.
#[cfg(windows)]
pub const WEBVIEW2_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,HardwareMediaKeyHandling --autoplay-policy=no-user-gesture-required";

#[cfg(target_os = "macos")]
const AUTH_USER_AGENT: Option<&str> = Some(
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15",
);
#[cfg(target_os = "linux")]
const AUTH_USER_AGENT: Option<&str> = Some(
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36",
);
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const AUTH_USER_AGENT: Option<&str> = None;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSession {
    pub cookie: String,
    #[serde(default)]
    pub auth_user: u32,
}

fn fallback_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_local_data_dir().ok().map(|d| d.join("session.json"))
}

fn keyring_entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER).map_err(|e| e.to_string())
}

pub fn load_session(app: &AppHandle) -> Option<StoredSession> {
    if let Ok(entry) = keyring_entry()
        && let Ok(raw) = entry.get_password()
        && let Ok(sess) = serde_json::from_str::<StoredSession>(&raw)
        && sapisid_from_cookie(&sess.cookie).is_some()
    {
        return Some(sess);
    }
    let path = fallback_path(app)?;
    let raw = fs::read_to_string(path).ok()?;
    let sess: StoredSession = serde_json::from_str(&raw).ok()?;
    sapisid_from_cookie(&sess.cookie).map(|_| sess)
}

pub fn save_session(app: &AppHandle, session: &StoredSession) -> Result<(), String> {
    let raw = serde_json::to_string(session).map_err(|e| e.to_string())?;
    if let Ok(entry) = keyring_entry()
        && entry.set_password(&raw).is_ok()
    {
        if let Some(path) = fallback_path(app) {
            let _ = fs::remove_file(path);
        }
        return Ok(());
    }
    let path = fallback_path(app).ok_or("no app data folder for session")?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(path, raw).map_err(|e| e.to_string())
}

pub fn clear_session(app: &AppHandle) {
    if let Ok(entry) = keyring_entry() {
        let _ = entry.delete_credential();
    }
    if let Some(path) = fallback_path(app) {
        let _ = fs::remove_file(path);
    }
}

/// Extracts `SAPISID` (or `__Secure-3PAPISID`) from a `Cookie` header string.
pub fn sapisid_from_cookie(cookie: &str) -> Option<String> {
    let mut three_p: Option<String> = None;
    for part in cookie.split(';') {
        let Some((name, val)) = part.trim().split_once('=') else { continue };
        let name = name.trim();
        let val = val.trim();
        if val.is_empty() {
            continue;
        }
        if name == "SAPISID" {
            return Some(val.to_string());
        }
        if name == "__Secure-3PAPISID" {
            three_p = Some(val.to_string());
        }
    }
    three_p
}

/// Computes `SAPISIDHASH <unix_sec>_<sha1_hex>` expected by YouTube InnerTube.
pub fn sapisid_hash(cookie: &str, origin: &str) -> Option<String> {
    let sapisid = sapisid_from_cookie(cookie)?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let mut hasher = Sha1::new();
    hasher.update(format!("{ts} {sapisid} {origin}").as_bytes());
    let hex: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("SAPISIDHASH {ts}_{hex}"))
}

/// Applies Google `Set-Cookie` headers onto an existing `Cookie` header string.
pub fn merge_set_cookies(cookie_header: &str, set_cookies: &[&str]) -> String {
    let mut map = BTreeMap::<String, String>::new();
    for part in cookie_header.split(';') {
        if let Some((name, val)) = part.trim().split_once('=') {
            let n = name.trim();
            let v = val.trim();
            if !n.is_empty() {
                map.insert(n.to_string(), v.to_string());
            }
        }
    }
    for header in set_cookies {
        let first = header.split(';').next().unwrap_or_default().trim();
        if let Some((name, val)) = first.split_once('=') {
            let n = name.trim();
            let v = val.trim();
            if !n.is_empty() {
                if v.is_empty() {
                    map.remove(n);
                } else {
                    map.insert(n.to_string(), v.to_string());
                }
            }
        }
    }
    map.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

#[cfg(target_os = "macos")]
fn domain_matches(host: &str, cookie_domain: &str) -> bool {
    let domain = cookie_domain.trim_start_matches('.');
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn collect_cookies(window: &WebviewWindow) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    let cookies: Vec<_> = window
        .cookies()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|cookie| {
            cookie.domain().is_some_and(|d| {
                domain_matches("music.youtube.com", d) || domain_matches("www.youtube.com", d)
            })
        })
        .collect();

    #[cfg(not(target_os = "macos"))]
    let cookies = {
        let mut list = window
            .cookies_for_url(YTM_URL.parse().map_err(|e| format!("{e}"))?)
            .map_err(|e| e.to_string())?;
        if let Ok(yt_cookies) = window.cookies_for_url("https://www.youtube.com/".parse().unwrap()) {
            list.extend(yt_cookies);
        }
        list
    };

    let mut by_name = BTreeMap::<String, String>::new();
    for c in cookies {
        let val = c.value().trim();
        if !val.is_empty() {
            by_name.insert(c.name().to_string(), val.to_string());
        }
    }
    let has_auth = by_name.keys().any(|name| AUTH_COOKIES.contains(&name.as_str()));
    if !has_auth {
        return Ok(String::new());
    }
    Ok(by_name
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; "))
}

fn on_music_page(window: &WebviewWindow) -> bool {
    window.url().is_ok_and(|url| url.domain() == Some("music.youtube.com"))
}

fn build_auth_window(app: &AppHandle) -> Result<WebviewWindow, String> {
    if let Some(existing) = app.get_webview_window(AUTH_LABEL) {
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(existing);
    }
    let url = WebviewUrl::External(SIGN_IN_URL.parse().expect("valid sign-in URL"));
    let builder = WebviewWindowBuilder::new(app, AUTH_LABEL, url)
        .title("Sign in · Dyno Music")
        .inner_size(980.0, 720.0)
        .center()
        .visible(true);
    #[cfg(windows)]
    let builder = builder.additional_browser_args(WEBVIEW2_ARGS);
    let builder = match AUTH_USER_AGENT {
        Some(ua) => builder.user_agent(ua),
        None => builder,
    };
    builder.build().map_err(|e| e.to_string())
}

/// Opens a temporary sign-in WebView window, captures cookies once YouTube Music finishes signing
/// in, updates backend session state, and destroys the WebView to free its memory.
pub async fn sign_in(app: &AppHandle, hub: &Hub) -> Result<(), String> {
    if hub.signing_in.swap(true, Ordering::SeqCst) {
        if let Some(win) = app.get_webview_window(AUTH_LABEL) {
            let _ = win.show();
            let _ = win.set_focus();
        }
        return Ok(());
    }

    let result = run_sign_in(app).await;
    hub.signing_in.store(false, Ordering::SeqCst);

    if let Some(win) = app.get_webview_window(AUTH_LABEL) {
        let _ = win.destroy();
    }

    match result {
        Ok(cookie) => {
            let stored = StoredSession { cookie, auth_user: 0 };
            save_session(app, &stored)?;
            crate::ytm_api::set_session(app, Some(stored));
            let info = SessionInfo {
                logged_in: true,
                url: YTM_URL.to_string(),
            };
            *hub.session.lock().unwrap() = Some(info.clone());
            emit_ui(app, "player://session", &info);
            eprintln!("[auth] signed in and temporary WebView closed");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

async fn run_sign_in(app: &AppHandle) -> Result<String, String> {
    let window = build_auth_window(app)?;
    let _ = window.show();
    let _ = window.set_focus();

    let polls = (SIGN_IN_TIMEOUT.as_millis() / POLL_INTERVAL.as_millis()) as u32;
    for _ in 0..polls {
        tokio::time::sleep(POLL_INTERVAL).await;
        let Some(win) = app.get_webview_window(AUTH_LABEL) else {
            return Err("sign-in window was closed".into());
        };
        if !win.is_visible().unwrap_or(false) {
            return Err("sign-in was cancelled".into());
        }
        if on_music_page(&win) {
            let cookie = collect_cookies(&win)?;
            if !cookie.is_empty() && sapisid_from_cookie(&cookie).is_some() {
                return Ok(cookie);
            }
        }
    }
    Err("sign-in timed out".into())
}

/// Clears saved session cookies and notifies the UI immediately.
pub fn sign_out(app: &AppHandle, hub: &Hub) -> Result<(), String> {
    clear_session(app);
    crate::ytm_api::set_session(app, None);
    if let Some(win) = app.get_webview_window(AUTH_LABEL) {
        let _ = win.clear_all_browsing_data();
        let _ = win.destroy();
    }
    let info = SessionInfo {
        logged_in: false,
        url: YTM_URL.to_string(),
    };
    *hub.session.lock().unwrap() = Some(info.clone());
    emit_ui(app, "player://session", &info);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_hashes_sapisid() {
        let cookie = "PREF=f6=80; __Secure-3PAPISID=abc3p; SAPISID=main123; SID=xyz";
        assert_eq!(sapisid_from_cookie(cookie).as_deref(), Some("main123"));
        let hash = sapisid_hash(cookie, YTM_ORIGIN).expect("expected SAPISIDHASH");
        assert!(hash.starts_with("SAPISIDHASH "));
        let (_, hex) = hash.trim_start_matches("SAPISIDHASH ").split_once('_').unwrap();
        assert_eq!(hex.len(), 40);
    }

    #[test]
    fn merges_set_cookies_and_drops_empty() {
        let base = "SAPISID=old; PREF=f1; SID=keep";
        let merged = merge_set_cookies(base, &[
            "SAPISID=fresh; Path=/; Secure",
            "PREF=; Max-Age=0",
            "__Secure-3PSID=added; HttpOnly",
        ]);
        assert!(merged.contains("SAPISID=fresh"));
        assert!(merged.contains("SID=keep"));
        assert!(merged.contains("__Secure-3PSID=added"));
        assert!(!merged.contains("PREF="));
    }
}
