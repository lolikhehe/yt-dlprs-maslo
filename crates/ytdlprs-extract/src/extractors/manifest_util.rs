use std::collections::BTreeMap;

use tokio_util::sync::CancellationToken;
use ytdlprs_core::manifest::dash::parse_dash_mpd;
use ytdlprs_core::manifest::hls::{HlsPlaylist, parse_hls_playlist};
use ytdlprs_core::{Format, Protocol};
use ytdlprs_http::HttpClient;

/// Fetch and expand an HLS master (or media) playlist into `Format` entries.
/// Returns an empty vector if the fetch or parse fails.
pub async fn expand_hls_formats(
    manifest_url: &str,
    id_prefix: &str,
    default_ext: &str,
    audio_only: bool,
    headers: &BTreeMap<String, String>,
    http: &HttpClient,
    cancel: &CancellationToken,
) -> Vec<Format> {
    let Ok(text) = http.get_text(manifest_url, headers, cancel).await else {
        return Vec::new();
    };
    let Ok(parsed) = parse_hls_playlist(&text, manifest_url) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    match parsed {
        HlsPlaylist::Master(master) => {
            for (idx, v) in master.variants.into_iter().enumerate() {
                let tbr = v.bandwidth.map(|b| b as f64 / 1000.0);
                out.push(Format {
                    format_id: format!("{id_prefix}-{idx}"),
                    format_note: v.name.clone(),
                    ext: default_ext.to_owned(),
                    url: v.uri.clone(),
                    protocol: Protocol::Hls,
                    width: v.width,
                    height: v.height,
                    fps: v.fps,
                    vcodec: if audio_only {
                        Some("none".into())
                    } else {
                        v.codecs.clone()
                    },
                    acodec: if audio_only { v.codecs.clone() } else { None },
                    tbr,
                    abr: if audio_only { tbr } else { None },
                    manifest_url: Some(manifest_url.to_owned()),
                    http_headers: headers.clone(),
                    hls_variant: Some(Box::new(v)),
                    ..Default::default()
                });
            }
        }
        HlsPlaylist::Media(_) => {
            out.push(Format {
                format_id: format!("{id_prefix}-0"),
                ext: default_ext.to_owned(),
                url: manifest_url.to_owned(),
                protocol: Protocol::Hls,
                vcodec: if audio_only {
                    Some("none".into())
                } else {
                    None
                },
                manifest_url: Some(manifest_url.to_owned()),
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    }
    out
}

/// Fetch and expand a DASH MPD manifest into `Format` entries.
pub async fn expand_dash_formats(
    manifest_url: &str,
    id_prefix: &str,
    headers: &BTreeMap<String, String>,
    http: &HttpClient,
    cancel: &CancellationToken,
) -> Vec<Format> {
    let Ok(xml) = http.get_text(manifest_url, headers, cancel).await else {
        return Vec::new();
    };
    let Ok(mpd) = parse_dash_mpd(&xml, manifest_url) else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(mpd.representations.len());
    for rep in mpd.representations {
        let is_audio = rep
            .mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("audio/"));
        let ext = if rep.mime_type.as_deref().is_some_and(|m| m.contains("webm")) {
            "webm"
        } else if is_audio {
            "m4a"
        } else {
            "mp4"
        };
        let tbr = rep.bandwidth.map(|b| b as f64 / 1000.0);
        out.push(Format {
            format_id: format!("{id_prefix}-{}", rep.id),
            ext: ext.to_owned(),
            url: manifest_url.to_owned(),
            protocol: Protocol::Dash,
            width: rep.width,
            height: rep.height,
            fps: rep.fps,
            vcodec: if is_audio {
                Some("none".into())
            } else {
                rep.codecs.clone()
            },
            acodec: if is_audio {
                rep.codecs.clone()
            } else {
                Some("none".into())
            },
            tbr,
            vbr: if is_audio { None } else { tbr },
            abr: if is_audio { tbr } else { None },
            asr: rep.audio_sampling_rate,
            language: rep.language.clone(),
            manifest_url: Some(manifest_url.to_owned()),
            http_headers: headers.clone(),
            dash_representation: Some(Box::new(rep)),
            ..Default::default()
        });
    }
    out
}

/// Slice a balanced JSON object `{...}` or array `[...]` starting at `s[0]`.
#[must_use]
pub fn slice_balanced_json_value(s: &str, open: char, close: char) -> Option<&str> {
    let start_byte = s.find(open)?;
    let sub = &s[start_byte..];
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;

    if open.is_ascii() && close.is_ascii() {
        let open_b = open as u8;
        let close_b = close as u8;
        for (idx, &b) in sub.as_bytes().iter().enumerate() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                continue;
            }
            if b == b'"' {
                in_string = true;
            } else if b == open_b {
                depth += 1;
            } else if b == close_b {
                depth -= 1;
                if depth == 0 {
                    return Some(&sub[..=idx]);
                }
            }
        }
        return None;
    }

    for (idx, ch) in sub.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some(&sub[..=idx]);
            }
        }
    }
    None
}
