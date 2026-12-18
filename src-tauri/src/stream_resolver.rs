//! Resolves a YouTube Music `videoId` into playable audio stream media in pure Rust.
//!
//! Resolution order:
//! 1. If `AudioQuality::High` is selected and the user is signed in, try `WEB_REMIX` + embedded
//!    QuickJS (`js_solver`) first so Premium 256 kbps Opus (`itag 774`) or high-bitrate formats
//!    are preferred.
//! 2. Primary fast progressive path: `IOS_PRODUCER` (plain unciphered `itag 140`/`139` URLs with
//!    full byte-range seeking and no 1 MiB PO-token cutoff, plus HLS fallback in the same response).
//! 3. Fall back to authenticated `WEB_REMIX` + `js_solver` (for account-gated tracks) or
//!    `VISIONOS` HLS (`itag 234`/`233`) when progressive streams are unavailable or truncated.

use std::sync::Arc;

use base64::Engine;
use reqwest::header;
use serde_json::{json, Value};

use crate::auth::{self, YTM_ORIGIN};
use crate::hls;
use crate::js_solver::JsSolver;
use crate::settings::AudioQuality;
use crate::ytm_api::{self, http_client};

const VISIONOS_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const IOS_PRODUCER_UA: &str = "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const WEB_REMIX_VERSION: &str = "1.20260707.12.00";

#[derive(Clone, Debug)]
pub enum StreamMedia {
    Progressive {
        url: String,
        size: u64,
        opus: bool,
        user_agent: String,
        cookie: Option<String>,
    },
    Hls {
        segments: Vec<String>,
        user_agent: String,
    },
}

#[derive(Clone, Debug)]
pub struct ResolvedStream {
    pub media: StreamMedia,
    pub duration_ms: u64,
    pub loudness_db: Option<f32>,
}

struct ClientProfile {
    name: &'static str,
    id: &'static str,
    version: &'static str,
    ua: &'static str,
    model: &'static str,
    os: &'static str,
    os_version: &'static str,
}

const VISIONOS: ClientProfile = ClientProfile {
    name: "VISIONOS",
    id: "101",
    version: "1.02",
    ua: VISIONOS_UA,
    model: "RealityDevice17,1",
    os: "visionOS",
    os_version: "26.5.23O471",
};

const IOS_PRODUCER: ClientProfile = ClientProfile {
    name: "IOS_PRODUCER",
    id: "92",
    version: "0.147.945",
    ua: IOS_PRODUCER_UA,
    model: "iPhone16,2",
    os: "iPhone",
    os_version: "18.3.2.22D82",
};

fn preferred_itags(quality: AudioQuality, include_premium: bool) -> Vec<u64> {
    match quality {
        AudioQuality::Low => vec![139, 249, 140, 250, 251],
        AudioQuality::Normal | AudioQuality::Auto => {
            if include_premium {
                vec![774, 251, 140, 250, 139]
            } else {
                vec![251, 140, 250, 139]
            }
        }
        AudioQuality::High => {
            if include_premium {
                vec![774, 141, 251, 140, 250, 139]
            } else {
                vec![141, 251, 140, 250, 139]
            }
        }
    }
}

fn is_original_audio(xtags: &str) -> bool {
    const PAIR: &[u8] = b"\x05acont\x12\x08original";
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(xtags.trim_end_matches('='))
        .is_ok_and(|bytes| bytes.windows(PAIR.len()).any(|w| w == PAIR))
}

fn pick_audio_format(formats: &[Value], itag: u64) -> Option<&Value> {
    let mut candidates = formats.iter().filter(|f| f["itag"].as_u64() == Some(itag));
    let all: Vec<&Value> = candidates.by_ref().collect();
    all.iter()
        .copied()
        .find(|f| f["xtags"].as_str().is_some_and(is_original_audio))
        .or_else(|| {
            all.iter()
                .copied()
                .find(|f| f["audioTrack"]["audioIsDefault"].as_bool() == Some(true))
        })
        .or_else(|| all.into_iter().next())
}

fn loudness_from(resp: &Value, format: &Value) -> Option<f32> {
    format["loudnessDb"].as_f64().map(|v| v as f32).or_else(|| {
        let cfg = &resp["playerConfig"]["audioConfig"];
        let track = cfg["trackAbsoluteLoudnessLkfs"]
            .as_f64()
            .or_else(|| cfg["perceptualLoudnessDb"].as_f64())?;
        let target = cfg["loudnessTargetLkfs"].as_f64().unwrap_or(-14.0);
        Some((track - target) as f32)
    })
}

async fn fetch_apple_player(
    video_id: &str,
    visitor_data: &str,
    profile: &ClientProfile,
) -> anyhow::Result<Value> {
    let mut client_json = json!({
        "clientName": profile.name,
        "clientVersion": profile.version,
        "deviceMake": "Apple",
        "deviceModel": profile.model,
        "userAgent": profile.ua,
        "osName": profile.os,
        "osVersion": profile.os_version,
        "hl": "en",
        "gl": "US",
    });
    if !visitor_data.is_empty() {
        client_json["visitorData"] = json!(visitor_data);
    }
    let body = json!({
        "context": { "client": client_json },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    });
    let mut req = http_client()
        .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .header(header::USER_AGENT, profile.ua)
        .header("X-YouTube-Client-Name", profile.id)
        .header("X-YouTube-Client-Version", profile.version)
        .header(header::ORIGIN, "https://www.youtube.com")
        .timeout(std::time::Duration::from_secs(8));
    if !visitor_data.is_empty() {
        req = req.header("X-Goog-Visitor-Id", visitor_data);
    }

    let resp: Value = req.json(&body).send().await?.error_for_status()?.json().await?;
    let status = resp["playabilityStatus"]["status"].as_str().unwrap_or("UNPLAYABLE");
    if status != "OK" {
        let reason = resp["playabilityStatus"]["reason"]
            .as_str()
            .unwrap_or("Stream unavailable");
        anyhow::bail!("{status}: {reason}");
    }
    Ok(resp)
}

fn extract_plain_progressive(
    resp: &Value,
    quality: AudioQuality,
    user_agent: &str,
    cookie: Option<String>,
) -> anyhow::Result<ResolvedStream> {
    let formats = resp["streamingData"]["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();

    for itag in preferred_itags(quality, false) {
        let Some(fmt) = pick_audio_format(formats, itag) else { continue };
        let Some(url) = fmt["url"].as_str() else { continue };
        let Some(size) = fmt["contentLength"].as_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let duration_ms = fmt["approxDurationMs"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        return Ok(ResolvedStream {
            media: StreamMedia::Progressive {
                url: url.to_string(),
                size,
                opus: matches!(itag, 249 | 250 | 251 | 774),
                user_agent: user_agent.to_string(),
                cookie,
            },
            duration_ms,
            loudness_db: loudness_from(resp, fmt),
        });
    }
    anyhow::bail!("no progressive audio format available")
}

async fn resolve_apple_hls(
    video_id: &str,
    visitor_data: &str,
    profile: &ClientProfile,
) -> anyhow::Result<ResolvedStream> {
    let resp = fetch_apple_player(video_id, visitor_data, profile).await?;
    resolve_hls_from_resp(&resp, profile.ua).await
}

async fn resolve_hls_from_resp(resp: &Value, user_agent: &str) -> anyhow::Result<ResolvedStream> {
    let master_url = resp["streamingData"]["hlsManifestUrl"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no HLS manifest in player response"))?;
    let formats = resp["streamingData"]["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let aac = pick_audio_format(formats, 140).or_else(|| pick_audio_format(formats, 139));
    let track_id = aac.and_then(|f| f["audioTrack"]["id"].as_str());

    let master_body = http_client()
        .get(master_url)
        .header(header::USER_AGENT, user_agent)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;

    let media_url = hls::find_audio_playlist(&master_body, "234", track_id)
        .or_else(|| hls::find_audio_playlist(&master_body, "233", track_id))
        .ok_or_else(|| anyhow::anyhow!("no AAC audio rendition (234/233) in HLS manifest"))?;
    let media_body = http_client()
        .get(&media_url)
        .header(header::USER_AGENT, user_agent)
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;

    let (segments, listed_secs) = hls::parse_media_segments(&media_body);
    anyhow::ensure!(!segments.is_empty(), "empty HLS media playlist");
    let duration_ms = aac
        .and_then(|f| f["approxDurationMs"].as_str()?.parse().ok())
        .unwrap_or((listed_secs * 1000.0) as u64);

    Ok(ResolvedStream {
        media: StreamMedia::Hls {
            segments,
            user_agent: user_agent.to_string(),
        },
        duration_ms,
        loudness_db: loudness_from(resp, aac.unwrap_or(&Value::Null)),
    })
}

async fn resolve_web_music(
    video_id: &str,
    visitor_data: &str,
    quality: AudioQuality,
    solver: &Arc<JsSolver>,
) -> anyhow::Result<ResolvedStream> {
    let sess = ytm_api::current_session()
        .ok_or_else(|| anyhow::anyhow!("signed-in session required for web player fallback"))?;
    let player_ver = solver.player().await?;

    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": WEB_REMIX_VERSION,
                "userAgent": WEB_UA,
                "hl": "en",
                "gl": "US",
                "visitorData": visitor_data,
            }
        },
        "videoId": video_id,
        "playbackContext": {
            "contentPlaybackContext": {
                "signatureTimestamp": player_ver.sts,
                "html5Preference": "HTML5_PREF_WANTS",
            }
        },
        "contentCheckOk": true,
        "racyCheckOk": true,
    });

    let mut req = http_client()
        .post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
        .header(header::USER_AGENT, WEB_UA)
        .header(header::ORIGIN, YTM_ORIGIN)
        .header("X-Origin", YTM_ORIGIN)
        .header("X-YouTube-Client-Name", "67")
        .header("X-YouTube-Client-Version", WEB_REMIX_VERSION)
        .header(header::COOKIE, &sess.cookie)
        .header("X-Goog-AuthUser", sess.auth_user.to_string())
        .timeout(std::time::Duration::from_secs(10));
    if !visitor_data.is_empty() {
        req = req.header("X-Goog-Visitor-Id", visitor_data);
    }
    if let Some(auth_hdr) = auth::sapisid_hash(&sess.cookie, YTM_ORIGIN) {
        req = req.header(header::AUTHORIZATION, auth_hdr);
    }

    let resp: Value = req.json(&body).send().await?.error_for_status()?.json().await?;
    let status = resp["playabilityStatus"]["status"].as_str().unwrap_or("UNPLAYABLE");
    if status != "OK" {
        let reason = resp["playabilityStatus"]["reason"]
            .as_str()
            .unwrap_or("Unplayable track");
        anyhow::bail!("{status}: {reason}");
    }

    let formats = resp["streamingData"]["adaptiveFormats"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();

    for itag in preferred_itags(quality, true) {
        let Some(fmt) = pick_audio_format(formats, itag) else { continue };
        let Some(size) = fmt["contentLength"].as_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let solved_url = solve_format_url(fmt, solver, &player_ver).await?;
        let duration_ms = fmt["approxDurationMs"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        return Ok(ResolvedStream {
            media: StreamMedia::Progressive {
                url: solved_url,
                size,
                opus: matches!(itag, 249 | 250 | 251 | 774),
                user_agent: WEB_UA.to_string(),
                cookie: Some(sess.cookie),
            },
            duration_ms,
            loudness_db: loudness_from(&resp, fmt),
        });
    }

    anyhow::bail!("no audio format in authenticated web_music response")
}

async fn solve_format_url(
    fmt: &Value,
    solver: &JsSolver,
    player_ver: &crate::js_solver::PlayerVersion,
) -> anyhow::Result<String> {
    let (base_url, sp, raw_sig) = if let Some(u) = fmt["url"].as_str() {
        (u.to_string(), "sig".to_string(), None)
    } else if let Some(cipher) = fmt["signatureCipher"].as_str().or_else(|| fmt["cipher"].as_str()) {
        let mut parsed = url::form_urlencoded::parse(cipher.as_bytes());
        let u = parsed.find(|(k, _)| k == "url").map(|(_, v)| v.into_owned());
        let mut parsed = url::form_urlencoded::parse(cipher.as_bytes());
        let sp = parsed
            .find(|(k, _)| k == "sp")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| "sig".to_string());
        let mut parsed = url::form_urlencoded::parse(cipher.as_bytes());
        let s = parsed.find(|(k, _)| k == "s").map(|(_, v)| v.into_owned());
        let url = u.ok_or_else(|| anyhow::anyhow!("missing url in signatureCipher"))?;
        (url, sp, s)
    } else {
        anyhow::bail!("format has neither url nor signatureCipher");
    };

    let mut url = url::Url::parse(&base_url)?;
    let raw_n = url
        .query_pairs()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.into_owned());

    if raw_n.is_none() && raw_sig.is_none() {
        return Ok(url.to_string());
    }

    let (solved_n, solved_sig) = solver.solve(player_ver, raw_n, raw_sig).await?;

    let mut pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "n" && k.as_ref() != sp)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if let Some(n_val) = solved_n {
        pairs.push(("n".into(), n_val));
    }
    if let Some(sig_val) = solved_sig {
        pairs.push((sp, sig_val));
    }

    url.query_pairs_mut().clear().extend_pairs(pairs);
    Ok(url.to_string())
}

/// Resolves an audio stream for `video_id`. Set `prefer_hls_fallback` when recovering from
/// a truncated/403 progressive download.
pub async fn resolve_audio(
    video_id: &str,
    quality: AudioQuality,
    solver: &Arc<JsSolver>,
    prefer_hls_fallback: bool,
) -> anyhow::Result<ResolvedStream> {
    let visitor_data = ytm_api::current_visitor_data().await;
    let signed_in = ytm_api::current_session().is_some();

    if prefer_hls_fallback {
        if let Ok(stream) = resolve_apple_hls(video_id, &visitor_data, &IOS_PRODUCER).await {
            return Ok(stream);
        }
        if let Ok(stream) = resolve_apple_hls(video_id, &visitor_data, &VISIONOS).await {
            return Ok(stream);
        }
        if signed_in {
            return resolve_web_music(video_id, &visitor_data, quality, solver).await;
        }
        anyhow::bail!("no HLS fallback audio stream available");
    }

    // Signed-in High quality checks web_music first for 256kbps Opus (itag 774).
    if signed_in
        && quality == AudioQuality::High
        && let Ok(stream) = resolve_web_music(video_id, &visitor_data, quality, solver).await
    {
        return Ok(stream);
    }

    // Fast primary path: IOS_PRODUCER progressive URLs (plain, full-range seekable, no 1 MiB 403 cutoff).
    match fetch_apple_player(video_id, &visitor_data, &IOS_PRODUCER).await {
        Ok(resp) => {
            if let Ok(stream) = extract_plain_progressive(&resp, quality, IOS_PRODUCER_UA, None) {
                return Ok(stream);
            }
            if let Ok(hls) = resolve_hls_from_resp(&resp, IOS_PRODUCER_UA).await {
                return Ok(hls);
            }
        }
        Err(producer_err) => {
            let msg = format!("{producer_err:#}");
            eprintln!("[stream] IOS_PRODUCER failed for {video_id}: {msg}");
            if signed_in
                && (msg.contains("LOGIN_REQUIRED") || msg.contains("UNPLAYABLE"))
                && let Ok(stream) = resolve_web_music(video_id, &visitor_data, quality, solver).await
            {
                return Ok(stream);
            }
        }
    }

    // Fallback: VISIONOS HLS (immune to progressive 1 MiB truncation), then web_music.
    if let Ok(resp) = fetch_apple_player(video_id, &visitor_data, &VISIONOS).await {
        if let Ok(hls) = resolve_hls_from_resp(&resp, VISIONOS_UA).await {
            return Ok(hls);
        }
        if let Ok(stream) = extract_plain_progressive(&resp, quality, VISIONOS_UA, None) {
            return Ok(stream);
        }
    }

    if signed_in {
        return resolve_web_music(video_id, &visitor_data, quality, solver).await;
    }

    resolve_apple_hls(video_id, &visitor_data, &VISIONOS).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selects_preferred_itag_and_loudness() {
        let resp = json!({
            "playerConfig": { "audioConfig": { "perceptualLoudnessDb": -6.5, "loudnessTargetLkfs": -14.0 } },
            "streamingData": {
                "adaptiveFormats": [
                    { "itag": 139, "url": "https://cdn/139", "contentLength": "1000", "approxDurationMs": "120000" },
                    { "itag": 141, "url": "https://cdn/141", "contentLength": "3000", "approxDurationMs": "120000", "loudnessDb": -7.5 },
                    { "itag": 251, "url": "https://cdn/251", "contentLength": "2000", "approxDurationMs": "120000" }
                ]
            }
        });
        let high = extract_plain_progressive(&resp, AudioQuality::High, "ua", None).unwrap();
        assert!(matches!(high.media, StreamMedia::Progressive { opus: false, ref url, size: 3000, .. } if url == "https://cdn/141"));
        assert_eq!(high.loudness_db, Some(-7.5));
        assert_eq!(high.duration_ms, 120000);

        let normal = extract_plain_progressive(&resp, AudioQuality::Normal, "ua", None).unwrap();
        assert!(matches!(normal.media, StreamMedia::Progressive { opus: true, ref url, size: 2000, .. } if url == "https://cdn/251"));
        assert_eq!(normal.loudness_db, Some(7.5));

        let low = extract_plain_progressive(&resp, AudioQuality::Low, "ua", None).unwrap();
        assert!(matches!(low.media, StreamMedia::Progressive { opus: false, ref url, size: 1000, .. } if url == "https://cdn/139"));
    }
}
