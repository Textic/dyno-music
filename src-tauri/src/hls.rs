//! Minimal HLS playlist parser and MPEG-TS AAC elementary stream extractor.
//!
//! When progressive range downloads for `visionOS` streams are throttled/truncated on some
//! networks, YouTube's HLS `itag 234` playlist serves AAC-LC segments cleanly.

/// Extracts the audio rendition URI matching `group_id` (e.g. `"234"`) and optional track ID.
pub fn find_audio_playlist(master_m3u8: &str, group_id: &str, audio_track_id: Option<&str>) -> Option<String> {
    let group_tag = format!("GROUP-ID=\"{group_id}\"");
    let matching = || {
        master_m3u8.lines().filter(|line| {
            line.starts_with("#EXT-X-MEDIA:")
                && line.contains("TYPE=AUDIO")
                && line.contains(&group_tag)
                && line.contains("URI=\"")
        })
    };
    let track_tag = audio_track_id.map(|id| format!("YT-EXT-AUDIO-CONTENT-ID=\"{id}\""));
    let chosen = track_tag
        .as_ref()
        .and_then(|tag| matching().find(|line| line.contains(tag)))
        .or_else(|| matching().next())?;
    let uri_start = chosen.find("URI=\"")? + 5;
    let rest = &chosen[uri_start..];
    let uri_end = rest.find('"')?;
    Some(rest[..uri_end].to_string())
}

/// Parses segment URLs and cumulative durations from a media `.m3u8` playlist.
pub fn parse_media_segments(media_m3u8: &str) -> (Vec<String>, f64) {
    let mut urls = Vec::new();
    let mut total_secs = 0.0;
    let mut current_dur = 0.0;

    for raw_line in media_m3u8.lines() {
        let line = raw_line.trim();
        if let Some(dur_str) = line.strip_prefix("#EXTINF:") {
            current_dur = dur_str
                .split(',')
                .next()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
        } else if !line.is_empty() && !line.starts_with('#') {
            urls.push(line.to_string());
            total_secs += current_dur;
            current_dur = 0.0;
        }
    }
    (urls, total_secs)
}

/// If `segment` is an MPEG-TS stream (188-byte packets starting with `0x47`), extracts its
/// ADTS audio payload so `rodio` / `symphonia` AAC decoders read it directly. Non-TS segments
/// (e.g. raw ADTS `.aac` or fMP4 `.mp4`) are returned unchanged.
pub fn strip_mpeg_ts_if_needed(segment: Vec<u8>) -> Vec<u8> {
    if segment.len() < 188 || segment[0] != 0x47 {
        return segment;
    }
    // Verify sync byte repeats at 188 bytes to avoid false positives on ADTS/MP4 data.
    if segment.get(188).copied() != Some(0x47) {
        return segment;
    }

    let mut out = Vec::with_capacity(segment.len());
    let mut audio_pid: Option<u16> = None;

    for pkt in segment.as_chunks::<188>().0 {
        if pkt[0] != 0x47 {
            continue;
        }
        let pusi = (pkt[1] & 0x40) != 0;
        let pid = (((pkt[1] & 0x1f) as u16) << 8) | (pkt[2] as u16);
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 || afc == 2 {
            continue;
        }
        let mut offset = 4usize;
        if afc == 3 {
            let af_len = *pkt.get(4).unwrap_or(&0) as usize;
            offset = 5 + af_len;
        }
        if offset >= 188 {
            continue;
        }
        let payload = &pkt[offset..];

        // Learn the first audio PES PID dynamically from stream_id 0xC0..=0xDF.
        if audio_pid.is_none() && pusi && payload.len() >= 9 && payload[0] == 0 && payload[1] == 0 && payload[2] == 1 {
            let stream_id = payload[3];
            if (0xC0..=0xDF).contains(&stream_id) {
                audio_pid = Some(pid);
            }
        }

        if audio_pid != Some(pid) {
            continue;
        }

        if pusi && payload.len() >= 9 && payload[0] == 0 && payload[1] == 0 && payload[2] == 1 {
            let pes_header_len = payload[8] as usize;
            let data_start = 9 + pes_header_len;
            if data_start < payload.len() {
                out.extend_from_slice(&payload[data_start..]);
            }
        } else {
            out.extend_from_slice(payload);
        }
    }

    if out.is_empty() { segment } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_master_and_media_playlists() {
        let master = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="233",NAME="low",URI="https://example.com/233.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234",NAME="en",YT-EXT-AUDIO-CONTENT-ID="orig",URI="https://example.com/234-orig.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="234",NAME="alt",URI="https://example.com/234-alt.m3u8"
"#;
        assert_eq!(
            find_audio_playlist(master, "234", Some("orig")).as_deref(),
            Some("https://example.com/234-orig.m3u8")
        );
        assert_eq!(
            find_audio_playlist(master, "233", None).as_deref(),
            Some("https://example.com/233.m3u8")
        );

        let media = "#EXTM3U\n#EXTINF:5.0,\nhttps://cdn/seg0.aac\n#EXTINF:4.5,\nhttps://cdn/seg1.aac\n#EXT-X-ENDLIST\n";
        let (urls, total) = parse_media_segments(media);
        assert_eq!(urls, vec!["https://cdn/seg0.aac", "https://cdn/seg1.aac"]);
        assert!((total - 9.5).abs() < 1e-6);
    }

    #[test]
    fn passes_raw_adts_and_strips_mpeg_ts() {
        let raw_adts = vec![0xFF, 0xF1, 0x50, 0x80, 0x01, 0xFF];
        assert_eq!(strip_mpeg_ts_if_needed(raw_adts.clone()), raw_adts);

        // Build 2 MPEG-TS 188-byte packets containing a PES audio header (stream_id = 0xC0).
        let mut ts = vec![0xFFu8; 376];
        for p in 0..2 {
            let base = p * 188;
            ts[base] = 0x47;
            ts[base + 1] = if p == 0 { 0x41 } else { 0x01 };
            ts[base + 2] = 0x00;
            ts[base + 3] = 0x10;
        }
        // PES header in packet 0: start code 00 00 01 C0, flags, header_data_length = 0.
        ts[4..13].copy_from_slice(&[0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x00, 0x00]);
        ts[13] = 0xDE;
        ts[188 + 4] = 0xAD;
        let stripped = strip_mpeg_ts_if_needed(ts);
        assert!(stripped.starts_with(&[0xDE]));
        assert!(stripped.contains(&0xAD));
    }
}
