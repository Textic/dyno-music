//! Direct YouTube Music InnerTube HTTP client (`WEB_REMIX` and `ANDROID_MUSIC`).
//!
//! Replaces evaluating `fetch()` inside a hidden browser page, cutting startup latency to zero
//! while preserving exact raw InnerTube JSON shapes expected by `src/shared/innertube/parsers.ts`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::auth::{self, StoredSession, YTM_ORIGIN, YTM_URL};

const FALLBACK_CLIENT_VERSION: &str = "1.20261006.10.00";
const WEB_REMIX_CLIENT_ID: &str = "67";
const ANDROID_MUSIC_NAME: &str = "ANDROID_MUSIC";
const ANDROID_MUSIC_ID: &str = "21";
const ANDROID_MUSIC_VERSION: &str = "7.21.50";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const ANDROID_UA: &str = "com.google.android.apps.youtube.music/7.21.50 (Linux; U; Android 13) gzip";
const CONFIG_TTL_SECS: u64 = 24 * 3600;
const CONSENT_COOKIE: &str = "SOCS=CAISAiAD";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WebConfig {
    client_version: String,
    visitor_data: String,
    fetched_at: u64,
}

pub struct YtmApi {
    config_path: Option<PathBuf>,
    config: tokio::sync::Mutex<WebConfig>,
    config_dirty: AtomicBool,
    session: Mutex<Option<StoredSession>>,
}

static INSTANCE: OnceLock<YtmApi> = OnceLock::new();

pub fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        reqwest::Client::builder()
            .gzip(true)
            .timeout(Duration::from_secs(15))
            .build()
            .expect("failed to construct InnerTube HTTP client")
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

pub fn init(app: &AppHandle, initial_session: Option<StoredSession>) {
    let config_path = app.path().app_local_data_dir().ok().map(|d| d.join("ytmapi.json"));
    let loaded: WebConfig = config_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let _ = INSTANCE.set(YtmApi {
        config_path,
        config: tokio::sync::Mutex::new(loaded),
        config_dirty: AtomicBool::new(false),
        session: Mutex::new(initial_session),
    });
}

fn api() -> Result<&'static YtmApi, String> {
    INSTANCE.get().ok_or_else(|| "InnerTube client not initialized".to_string())
}

pub fn set_session(_app: &AppHandle, session: Option<StoredSession>) {
    if let Ok(inst) = api() {
        *inst.session.lock().unwrap() = session;
        // Force fetching a fresh account-bound visitorData on the next InnerTube request.
        inst.config_dirty.store(true, Ordering::Release);
        if let Ok(mut cfg) = inst.config.try_lock() {
            cfg.visitor_data.clear();
            cfg.fetched_at = 0;
        }
        if let Some(path) = &inst.config_path {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn current_session() -> Option<StoredSession> {
    api().ok().and_then(|i| i.session.lock().unwrap().clone())
}

pub async fn current_visitor_data() -> String {
    let Ok(inst) = api() else { return String::new() };
    inst.ensure_config().await.visitor_data
}

/// Extracts `"KEY":"VALUE"` strings embedded in YouTube Music's initial HTML script.
fn extract_ytcfg_str(html: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = html.find(&needle)? + needle.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

impl YtmApi {
    async fn ensure_config(&self) -> WebConfig {
        let mut cfg = self.config.lock().await;
        let dirty = self.config_dirty.swap(false, Ordering::AcqRel);
        let fresh = !dirty
            && !cfg.client_version.is_empty()
            && !cfg.visitor_data.is_empty()
            && now_secs().saturating_sub(cfg.fetched_at) < CONFIG_TTL_SECS;
        if fresh {
            return cfg.clone();
        }
        if dirty {
            cfg.visitor_data.clear();
            cfg.fetched_at = 0;
        }

        let cookie_header = self
            .session
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| s.cookie.clone())
            .unwrap_or_else(|| CONSENT_COOKIE.to_string());

        if let Ok(resp) = http_client()
            .get(YTM_URL)
            .header(header::USER_AGENT, WEB_UA)
            .header(header::COOKIE, cookie_header)
            .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .timeout(Duration::from_secs(10))
            .send()
            .await
            && let Ok(html) = resp.text().await
        {
            if let Some(ver) = extract_ytcfg_str(&html, "INNERTUBE_CLIENT_VERSION") {
                cfg.client_version = ver;
            }
            if let Some(vis) = extract_ytcfg_str(&html, "VISITOR_DATA") {
                cfg.visitor_data = vis;
            }
        }

        if cfg.client_version.is_empty() {
            cfg.client_version = FALLBACK_CLIENT_VERSION.to_string();
        }
        cfg.fetched_at = now_secs();
        if let Some(path) = &self.config_path {
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            if let Ok(text) = serde_json::to_string_pretty(&*cfg) {
                let _ = fs::write(path, text);
            }
        }
        cfg.clone()
    }
}

/// Calls a YouTube Music InnerTube endpoint cleanly as either `WEB_REMIX` (default) or `android`.
pub async fn call(
    app: Option<&AppHandle>,
    endpoint: &str,
    body: Value,
    client: Option<&str>,
) -> Result<Value, String> {
    let inst = api()?;
    let cfg = inst.ensure_config().await;
    let session = inst.session.lock().unwrap().clone();
    let is_android = client == Some("android");

    let client_obj = if is_android {
        json!({
            "clientName": ANDROID_MUSIC_NAME,
            "clientVersion": ANDROID_MUSIC_VERSION,
            "osName": "Android",
            "osVersion": "13",
            "androidSdkVersion": 33,
            "hl": "en",
            "gl": "US",
            "visitorData": cfg.visitor_data,
        })
    } else {
        json!({
            "clientName": "WEB_REMIX",
            "clientVersion": cfg.client_version,
            "hl": "en",
            "gl": "US",
            "visitorData": cfg.visitor_data,
            "userAgent": WEB_UA,
        })
    };

    let mut payload = match body {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    payload.insert("context".into(), json!({ "client": client_obj }));

    let url = format!("{YTM_ORIGIN}/youtubei/v1/{endpoint}?prettyPrint=false");
    let mut req = http_client()
        .post(&url)
        .header(header::USER_AGENT, if is_android { ANDROID_UA } else { WEB_UA })
        .header(header::CONTENT_TYPE, "application/json")
        .header("X-Origin", YTM_ORIGIN)
        .header(header::ORIGIN, YTM_ORIGIN)
        .header(header::REFERER, YTM_URL)
        .header("X-YouTube-Client-Name", if is_android { ANDROID_MUSIC_ID } else { WEB_REMIX_CLIENT_ID })
        .header(
            "X-YouTube-Client-Version",
            if is_android { ANDROID_MUSIC_VERSION } else { &cfg.client_version },
        );

    if !cfg.visitor_data.is_empty() {
        req = req.header("X-Goog-Visitor-Id", &cfg.visitor_data);
    }

    if let Some(ref sess) = session {
        req = req
            .header(header::COOKIE, &sess.cookie)
            .header("X-Goog-AuthUser", sess.auth_user.to_string());
        if let Some(auth_hdr) = auth::sapisid_hash(&sess.cookie, YTM_ORIGIN) {
            req = req.header(header::AUTHORIZATION, auth_hdr);
        }
    } else {
        req = req.header(header::COOKIE, CONSENT_COOKIE);
    }

    let response = req.json(&Value::Object(payload)).send().await.map_err(|e| e.to_string())?;
    let status = response.status();

    // Persist rotated session cookies returned by Google so long-lived logins stay valid.
    let set_cookies: Vec<String> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    if !set_cookies.is_empty()
        && let Some(mut sess) = inst.session.lock().unwrap().clone()
    {
        let refs: Vec<&str> = set_cookies.iter().map(String::as_str).collect();
        let merged = auth::merge_set_cookies(&sess.cookie, &refs);
        if merged != sess.cookie {
            sess.cookie = merged;
            *inst.session.lock().unwrap() = Some(sess.clone());
            if let Some(app_handle) = app {
                let _ = auth::save_session(app_handle, &sess);
            }
        }
    }

    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        let brief: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect();
        return Err(format!("InnerTube \"{endpoint}\" answered HTTP {status}: {brief}"));
    }

    response.json::<Value>().await.map_err(|e| e.to_string())
}
