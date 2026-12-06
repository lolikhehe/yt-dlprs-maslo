use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, PlaylistEntry, PlaylistInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::manifest_util::slice_balanced_json_value;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const SOUNDCLOUD_HOSTS: &[&str] = &["soundcloud.com", "on.soundcloud.com"];

#[derive(Debug, Default)]
pub struct SoundCloudExtractor;

impl SoundCloudExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for SoundCloudExtractor {
    fn name(&self) -> &'static str {
        "soundcloud"
    }

    fn hosts(&self) -> &'static [&'static str] {
        SOUNDCLOUD_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return false;
        };
        let stripped = host.strip_prefix("www.").unwrap_or(&host);
        if stripped != "soundcloud.com" && stripped != "on.soundcloud.com" {
            return false;
        }
        url.path_segments()
            .is_some_and(|mut segs| segs.any(|s| !s.is_empty()))
    }

    fn extract<'a>(
        &'a self,
        url: &'a Url,
        http: &'a HttpClient,
        options: &'a ExtractOptions,
        _js_solver: &'a Arc<dyn JsChallengeSolver>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ExtractResult, ExtractError>> {
        Box::pin(async move {
            let html = http
                .get_text(url.as_str(), &options.extra_headers, cancel)
                .await?;
            let hydration =
                extract_sc_hydration(&html).ok_or_else(|| ExtractError::ExtractionFailed {
                    extractor: "soundcloud",
                    message: format!("could not locate SoundCloud hydration data on '{url}'"),
                })?;

            let client_id = extract_client_id(&html);
            let mut result = parse_sc_hydration(url.as_str(), &hydration, &options.extra_headers)?;

            if let ExtractResult::Video(ref mut info) = result {
                resolve_transcoding_endpoints(
                    info,
                    client_id.as_deref(),
                    http,
                    &options.extra_headers,
                    cancel,
                )
                .await;
            }

            Ok(result)
        })
    }
}

#[must_use]
pub fn extract_sc_hydration(html: &str) -> Option<Value> {
    for marker in [
        "window.__sc_hydration = ",
        "window.__sc_hydration=",
        "__sc_hydration = ",
    ] {
        if let Some(idx) = html.find(marker)
            && let Some(slice) = slice_balanced_json_value(&html[idx + marker.len()..], '[', ']')
            && let Ok(val) = serde_json::from_str::<Value>(slice)
        {
            return Some(val);
        }
    }
    None
}

fn extract_client_id(html: &str) -> Option<String> {
    static CLIENT_ID_RE: OnceLock<Regex> = OnceLock::new();
    let re = CLIENT_ID_RE.get_or_init(|| {
        Regex::new(r"client_id=([A-Za-z0-9]{20,40})").expect("valid client_id regex")
    });
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

async fn resolve_transcoding_endpoints(
    info: &mut MediaInfo,
    client_id: Option<&str>,
    http: &HttpClient,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) {
    for fmt in &mut info.formats {
        if !fmt.url.contains("api-v2.soundcloud.com/media/") {
            continue;
        }
        let query_url = if let Some(cid) = client_id {
            let sep = if fmt.url.contains('?') { '&' } else { '?' };
            format!("{}{sep}client_id={cid}", fmt.url)
        } else {
            fmt.url.clone()
        };
        if let Ok(resp) = http.get_json::<Value>(&query_url, headers, cancel).await
            && let Some(resolved) = resp.get("url").and_then(Value::as_str)
        {
            resolved.clone_into(&mut fmt.url);
            if fmt.protocol == Protocol::Hls {
                fmt.manifest_url = Some(resolved.to_owned());
            }
        }
    }
}

pub fn parse_sc_hydration(
    original_url: &str,
    hydration: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<ExtractResult, ExtractError> {
    let items = hydration
        .as_array()
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "soundcloud",
            message: "SoundCloud hydration payload is not an array".into(),
        })?;

    if let Some(sound) = find_hydratable(items, "sound") {
        let info = parse_sound_object(original_url, sound, headers)?;
        return Ok(ExtractResult::Video(Box::new(info)));
    }

    if let Some(playlist) = find_hydratable(items, "playlist") {
        let pl = parse_playlist_object(original_url, playlist);
        return Ok(ExtractResult::Playlist(Box::new(pl)));
    }

    Err(ExtractError::ExtractionFailed {
        extractor: "soundcloud",
        message: format!("no sound or playlist entry in SoundCloud hydration for '{original_url}'"),
    })
}

fn find_hydratable<'a>(items: &'a [Value], kind: &str) -> Option<&'a Value> {
    items.iter().find_map(|entry| {
        if entry.get("hydratable").and_then(Value::as_str) == Some(kind) {
            entry.get("data").filter(|d| !d.is_null())
        } else {
            None
        }
    })
}

fn parse_sound_object(
    original_url: &str,
    data: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    let id = data
        .get("id")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "track".to_owned());

    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let description = data
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let duration = data
        .get("duration")
        .and_then(Value::as_f64)
        .map(|ms| ms / 1000.0);
    let view_count = data.get("playback_count").and_then(Value::as_u64);
    let like_count = data.get("likes_count").and_then(Value::as_u64);
    let uploader = data
        .pointer("/user/username")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = data
        .pointer("/user/permalink")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let webpage_url = data
        .get("permalink_url")
        .and_then(Value::as_str)
        .unwrap_or(original_url)
        .to_owned();

    let mut thumbnails = Vec::new();
    if let Some(art) = data.get("artwork_url").and_then(Value::as_str) {
        let hi_res = art.replace("-large.", "-t500x500.");
        thumbnails.push(Thumbnail {
            id: Some("t500x500".into()),
            url: hi_res,
            width: Some(500),
            height: Some(500),
            ..Default::default()
        });
    }

    let track_auth = data
        .get("track_authorization")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let mut formats = Vec::new();
    if let Some(transcodings) = data
        .pointer("/media/transcodings")
        .and_then(Value::as_array)
    {
        for (idx, tr) in transcodings.iter().enumerate() {
            let Some(raw_url) = tr.get("url").and_then(Value::as_str) else {
                continue;
            };
            let preset = tr.get("preset").and_then(Value::as_str).unwrap_or("audio");
            let proto_raw = tr
                .pointer("/format/protocol")
                .and_then(Value::as_str)
                .unwrap_or("progressive");
            let mime = tr
                .pointer("/format/mime_type")
                .and_then(Value::as_str)
                .unwrap_or("audio/mpeg");

            let protocol = if proto_raw.contains("hls") {
                Protocol::Hls
            } else {
                Protocol::Http
            };

            let (ext, acodec, abr) = if mime.contains("opus") || preset.starts_with("opus") {
                ("opus", "opus", Some(64.0))
            } else if mime.contains("mp4") || preset.starts_with("aac") {
                ("m4a", "aac", Some(160.0))
            } else {
                ("mp3", "mp3", Some(128.0))
            };

            let stream_url = if let Some(auth) = track_auth
                && !raw_url.contains("track_authorization=")
            {
                let sep = if raw_url.contains('?') { '&' } else { '?' };
                format!("{raw_url}{sep}track_authorization={auth}")
            } else {
                raw_url.to_owned()
            };

            let format_id = format!("{proto_raw}_{preset}_{idx}");
            formats.push(Format {
                format_id,
                format_note: Some(preset.to_owned()),
                ext: ext.to_owned(),
                url: stream_url,
                protocol,
                vcodec: Some("none".into()),
                acodec: Some(acodec.to_owned()),
                abr,
                tbr: abr,
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "soundcloud",
            message: format!("no transcoding streams found for SoundCloud track '{id}'"),
        });
    }

    let primary_ext = formats
        .first()
        .map_or_else(|| "mp3".to_owned(), |f| f.ext.clone());

    Ok(MediaInfo {
        id,
        extractor: "soundcloud".into(),
        extractor_key: "Soundcloud".into(),
        title,
        description,
        uploader,
        uploader_id,
        duration,
        view_count,
        like_count,
        webpage_url,
        original_url: original_url.to_owned(),
        ext: primary_ext,
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    })
}

fn parse_playlist_object(original_url: &str, data: &Value) -> PlaylistInfo {
    let id = data
        .get("id")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "set".to_owned());
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let uploader = data
        .pointer("/user/username")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let webpage_url = data
        .get("permalink_url")
        .and_then(Value::as_str)
        .unwrap_or(original_url)
        .to_owned();

    let mut entries = Vec::new();
    if let Some(tracks) = data.get("tracks").and_then(Value::as_array) {
        for tr in tracks {
            let Some(tid) = tr.get("id").and_then(Value::as_u64).map(|n| n.to_string()) else {
                continue;
            };
            let Some(turl) = tr.get("permalink_url").and_then(Value::as_str) else {
                continue;
            };
            let track_title = tr.get("title").and_then(Value::as_str).map(str::to_owned);
            let track_dur = tr
                .get("duration")
                .and_then(Value::as_f64)
                .map(|ms| ms / 1000.0);
            entries.push(PlaylistEntry {
                id: tid,
                title: track_title,
                url: turl.to_owned(),
                duration: track_dur,
            });
        }
    }

    PlaylistInfo {
        id,
        extractor: "soundcloud".into(),
        extractor_key: "SoundcloudSet".into(),
        title,
        uploader,
        webpage_url,
        entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_parses_soundcloud_track_hydration() {
        let html = r#"
        <html><head></head><body>
        <script>window.__sc_hydration = [
            {"hydratable": "user", "data": {"id": 1}},
            {"hydratable": "sound", "data": {
                "id": 987654321,
                "title": "Synthwave Sunset",
                "description": "Chill track",
                "duration": 185000,
                "playback_count": 12000,
                "likes_count": 450,
                "permalink_url": "https://soundcloud.com/artist/synthwave-sunset",
                "artwork_url": "https://i1.sndcdn.com/artworks-0001-large.jpg",
                "track_authorization": "auth_tok",
                "user": { "username": "ArtistName", "permalink": "artist" },
                "media": {
                    "transcodings": [
                        {
                            "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:987654321/stream/hls",
                            "preset": "mp3_0_1",
                            "format": { "protocol": "hls", "mime_type": "audio/mpeg" }
                        },
                        {
                            "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:987654321/stream/progressive",
                            "preset": "opus_0_0",
                            "format": { "protocol": "progressive", "mime_type": "audio/ogg; codecs=\"opus\"" }
                        }
                    ]
                }
            }}
        ];</script>
        </body></html>"#;

        let hydration = extract_sc_hydration(html).unwrap();
        let res = parse_sc_hydration(
            "https://soundcloud.com/artist/synthwave-sunset",
            &hydration,
            &BTreeMap::new(),
        )
        .unwrap();

        match res {
            ExtractResult::Video(info) => {
                assert_eq!(info.id, "987654321");
                assert_eq!(info.title, "Synthwave Sunset");
                assert_eq!(info.uploader.as_deref(), Some("ArtistName"));
                assert_eq!(info.duration, Some(185.0));
                assert_eq!(info.formats.len(), 2);
                assert_eq!(info.formats[0].ext, "mp3");
                assert_eq!(info.formats[0].protocol, Protocol::Hls);
                assert_eq!(info.formats[1].ext, "opus");
                assert!(info.formats[1].url.contains("track_authorization=auth_tok"));
            }
            ExtractResult::Playlist(_) => panic!("expected Video"),
        }
    }

    #[test]
    fn parses_soundcloud_playlist_hydration() {
        let hydration = serde_json::json!([
            {
                "hydratable": "playlist",
                "data": {
                    "id": 555,
                    "title": "My Set",
                    "permalink_url": "https://soundcloud.com/artist/sets/my-set",
                    "user": { "username": "Curator" },
                    "tracks": [
                        {
                            "id": 11,
                            "title": "Track One",
                            "permalink_url": "https://soundcloud.com/artist/track-one",
                            "duration": 120_000
                        }
                    ]
                }
            }
        ]);
        let res = parse_sc_hydration(
            "https://soundcloud.com/artist/sets/my-set",
            &hydration,
            &BTreeMap::new(),
        )
        .unwrap();
        match res {
            ExtractResult::Playlist(pl) => {
                assert_eq!(pl.title, "My Set");
                assert_eq!(pl.entries.len(), 1);
                assert_eq!(pl.entries[0].duration, Some(120.0));
            }
            ExtractResult::Video(_) => panic!("expected Playlist"),
        }
    }
}
