use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, PlaylistEntry, PlaylistInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const BANDCAMP_HOSTS: &[&str] = &["bandcamp.com"];

#[derive(Debug, Default)]
pub struct BandcampExtractor;

impl BandcampExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for BandcampExtractor {
    fn name(&self) -> &'static str {
        "bandcamp"
    }

    fn hosts(&self) -> &'static [&'static str] {
        BANDCAMP_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return false;
        };
        let stripped = host.strip_prefix("www.").unwrap_or(&host);
        if stripped != "bandcamp.com" && !stripped.ends_with(".bandcamp.com") {
            return false;
        }
        url.path_segments()
            .is_some_and(|mut segs| segs.any(|s| matches!(s, "track" | "album")))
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
            let tralbum =
                extract_tralbum_json(&html).ok_or_else(|| ExtractError::ExtractionFailed {
                    extractor: "bandcamp",
                    message: format!("could not locate Bandcamp tralbum metadata on '{url}'"),
                })?;

            parse_bandcamp_tralbum(url, &tralbum, &options.extra_headers)
        })
    }
}

#[must_use]
pub fn extract_tralbum_json(html: &str) -> Option<Value> {
    static TRALBUM_RE: OnceLock<Regex> = OnceLock::new();
    let re = TRALBUM_RE.get_or_init(|| {
        Regex::new(r#"data-tralbum=["']([^"']+)["']"#).expect("valid tralbum regex")
    });
    let escaped = re.captures(html)?.get(1)?.as_str();
    let unescaped = unescape_html_entities(escaped);
    serde_json::from_str(&unescaped).ok()
}

fn unescape_html_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(after) = rest.strip_prefix("&quot;") {
            out.push('"');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&amp;") {
            out.push('&');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&lt;") {
            out.push('<');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&gt;") {
            out.push('>');
            rest = after;
        } else if let Some(after) = rest
            .strip_prefix("&#39;")
            .or_else(|| rest.strip_prefix("&#x27;"))
        {
            out.push('\'');
            rest = after;
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

pub fn parse_bandcamp_tralbum(
    page_url: &Url,
    tralbum: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<ExtractResult, ExtractError> {
    let item_type = tralbum
        .get("item_type")
        .and_then(Value::as_str)
        .unwrap_or("track");
    let artist = tralbum
        .get("artist")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let current = tralbum.get("current").unwrap_or(&Value::Null);
    let current_title = current
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Bandcamp")
        .to_owned();
    let id = tralbum
        .get("id")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "bandcamp".to_owned());

    let art_url = tralbum
        .get("art_id")
        .and_then(Value::as_u64)
        .map(|aid| format!("https://f4.bcbits.com/img/a{aid}_10.jpg"));
    let mut thumbnails = Vec::new();
    if let Some(ref u) = art_url {
        thumbnails.push(Thumbnail {
            id: Some("art".into()),
            url: u.clone(),
            ..Default::default()
        });
    }

    let trackinfo = tralbum
        .get("trackinfo")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);

    if item_type == "album" || (trackinfo.len() > 1 && page_url.path().contains("/album/")) {
        let mut entries = Vec::with_capacity(trackinfo.len());
        for (idx, tr) in trackinfo.iter().enumerate() {
            let tid = tr
                .get("track_id")
                .or_else(|| tr.get("id"))
                .and_then(Value::as_u64)
                .map_or_else(|| (idx + 1).to_string(), |n| n.to_string());
            let ttitle = tr.get("title").and_then(Value::as_str).map(str::to_owned);
            let duration = tr.get("duration").and_then(Value::as_f64);
            let Some(title_link) = tr.get("title_link").and_then(Value::as_str) else {
                continue;
            };
            let track_url = page_url
                .join(title_link)
                .map_or_else(|_| title_link.to_owned(), |u| u.to_string());
            entries.push(PlaylistEntry {
                id: tid,
                title: ttitle,
                url: track_url.clone(),
                duration,
                webpage_url: Some(track_url),
                uploader: artist.clone(),
                artist: artist.clone(),
                album: Some(current_title.clone()),
                thumbnail: art_url.clone(),
                thumbnails: thumbnails.clone(),
                ..Default::default()
            });
        }
        let playlist_count = Some(entries.len());
        return Ok(ExtractResult::Playlist(Box::new(PlaylistInfo {
            id,
            extractor: "bandcamp:album".into(),
            extractor_key: "BandcampAlbum".into(),
            title: current_title,
            uploader: artist,
            webpage_url: page_url.to_string(),
            playlist_count,
            entries,
        })));
    }

    let tr = trackinfo.first().ok_or_else(|| ExtractError::Unavailable {
        extractor: "bandcamp",
        reason: format!("no trackinfo entries found on '{page_url}'"),
    })?;

    let track_id = tr
        .get("track_id")
        .or_else(|| tr.get("id"))
        .and_then(Value::as_u64)
        .map_or(id, |n| n.to_string());
    let track_title = tr
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&current_title)
        .to_owned();
    let duration = tr.get("duration").and_then(Value::as_f64);
    let album_title = tralbum
        .get("album_url")
        .and_then(Value::as_str)
        .and(None::<String>);

    let mut formats = Vec::new();
    if let Some(files) = tr.get("file").and_then(Value::as_object) {
        for (fmt_key, val) in files {
            let Some(stream_url) = val.as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let (ext, acodec, abr) = parse_bandcamp_format_key(fmt_key);
            formats.push(Format {
                format_id: fmt_key.clone(),
                ext: ext.to_owned(),
                url: stream_url.to_owned(),
                protocol: Protocol::Http,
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
        return Err(ExtractError::Unavailable {
            extractor: "bandcamp",
            reason: format!("no playable Bandcamp stream found for '{page_url}'"),
        });
    }

    let primary_ext = formats
        .first()
        .map_or_else(|| "mp3".to_owned(), |f| f.ext.clone());

    Ok(ExtractResult::Video(Box::new(MediaInfo {
        id: track_id,
        extractor: "bandcamp".into(),
        extractor_key: "Bandcamp".into(),
        title: track_title.clone(),
        track: Some(track_title),
        artist: artist.clone(),
        creator: artist.clone(),
        album: album_title,
        uploader: artist,
        duration,
        thumbnail: art_url,
        webpage_url: page_url.to_string(),
        original_url: page_url.to_string(),
        ext: primary_ext,
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    })))
}

fn parse_bandcamp_format_key(key: &str) -> (&'static str, &'static str, Option<f64>) {
    let lower = key.to_ascii_lowercase();
    if lower.starts_with("mp3-128") {
        ("mp3", "mp3", Some(128.0))
    } else if lower.starts_with("mp3-v0") {
        ("mp3", "mp3", Some(245.0))
    } else if lower.starts_with("mp3-320") {
        ("mp3", "mp3", Some(320.0))
    } else if lower.contains("flac") {
        ("flac", "flac", None)
    } else if lower.contains("opus") {
        ("opus", "opus", None)
    } else if lower.contains("aac") || lower.contains("m4a") {
        ("m4a", "aac", None)
    } else {
        ("mp3", "mp3", None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bandcamp_track_and_album_fixtures() {
        let track_html = r#"<html><body><div data-tralbum="{&quot;item_type&quot;:&quot;track&quot;,&quot;id&quot;:42,&quot;artist&quot;:&quot;C418&quot;,&quot;art_id&quot;:12345,&quot;current&quot;:{&quot;title&quot;:&quot;Subwoofer Lullaby&quot;},&quot;trackinfo&quot;:[{&quot;track_id&quot;:3682947588,&quot;title&quot;:&quot;Subwoofer Lullaby&quot;,&quot;duration&quot;:208.5,&quot;file&quot;:{&quot;mp3-128&quot;:&quot;https://t4.bcbits.com/stream/abc/mp3-128/3682947588&quot;}}]}"></div></body></html>"#;
        let tralbum = extract_tralbum_json(track_html).unwrap();
        let url = Url::parse("https://c418.bandcamp.com/track/subwoofer-lullaby").unwrap();
        match parse_bandcamp_tralbum(&url, &tralbum, &BTreeMap::new()).unwrap() {
            ExtractResult::Video(info) => {
                assert_eq!(info.id, "3682947588");
                assert_eq!(info.title, "Subwoofer Lullaby");
                assert_eq!(info.artist.as_deref(), Some("C418"));
                assert_eq!(info.formats[0].ext, "mp3");
                assert_eq!(
                    info.thumbnail.as_deref(),
                    Some("https://f4.bcbits.com/img/a12345_10.jpg")
                );
            }
            ExtractResult::Playlist(_) => panic!("expected Video"),
        }

        let album_val = serde_json::json!({
            "item_type": "album",
            "id": 99,
            "artist": "C418",
            "art_id": 54321,
            "current": { "title": "Minecraft - Volume Alpha" },
            "trackinfo": [
                { "track_id": 1, "title": "Key", "duration": 65.0, "title_link": "/track/key" },
                { "track_id": 2, "title": "Door", "duration": 111.0, "title_link": "/track/door" }
            ]
        });
        let album_url =
            Url::parse("https://c418.bandcamp.com/album/minecraft-volume-alpha").unwrap();
        match parse_bandcamp_tralbum(&album_url, &album_val, &BTreeMap::new()).unwrap() {
            ExtractResult::Playlist(pl) => {
                assert_eq!(pl.title, "Minecraft - Volume Alpha");
                assert_eq!(pl.playlist_count, Some(2));
                assert_eq!(pl.entries.len(), 2);
                assert_eq!(pl.entries[0].url, "https://c418.bandcamp.com/track/key");
            }
            ExtractResult::Video(_) => panic!("expected Playlist"),
        }
    }
}
