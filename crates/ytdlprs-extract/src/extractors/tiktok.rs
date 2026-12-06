use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::manifest_util::slice_balanced_json_value;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const TIKTOK_HOSTS: &[&str] = &["tiktok.com", "vm.tiktok.com", "vt.tiktok.com"];

#[derive(Debug, Default)]
pub struct TikTokExtractor;

impl TikTokExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for TikTokExtractor {
    fn name(&self) -> &'static str {
        "tiktok"
    }

    fn hosts(&self) -> &'static [&'static str] {
        TIKTOK_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return false;
        };
        let stripped = host.strip_prefix("www.").unwrap_or(&host);
        if stripped == "vm.tiktok.com" || stripped == "vt.tiktok.com" {
            return url
                .path_segments()
                .is_some_and(|mut s| s.any(|seg| !seg.is_empty()));
        }
        if stripped == "tiktok.com" || stripped.ends_with(".tiktok.com") {
            return extract_tiktok_video_id(url).is_some() || url.path().starts_with("/t/");
        }
        false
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
            let mut headers = options.extra_headers.clone();
            headers
                .entry("Referer".into())
                .or_insert_with(|| "https://www.tiktok.com/".to_owned());

            let html = http.get_text(url.as_str(), &headers, cancel).await?;
            let data = extract_tiktok_json_from_html(&html).ok_or_else(|| {
                ExtractError::ExtractionFailed {
                    extractor: "tiktok",
                    message: format!("could not find TikTok rehydration JSON on '{url}'"),
                }
            })?;
            let fallback_id = extract_tiktok_video_id(url).unwrap_or_else(|| "tiktok".to_owned());
            let info = parse_tiktok_data(&fallback_id, url.as_str(), &data, &headers)?;
            Ok(ExtractResult::Video(Box::new(info)))
        })
    }
}

#[must_use]
pub fn extract_tiktok_video_id(url: &Url) -> Option<String> {
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segs.iter().position(|&s| s == "video" || s == "v")
        && let Some(id) = segs.get(pos + 1)
    {
        let clean = id.trim_end_matches(".html");
        if !clean.is_empty() && clean.bytes().all(|b| b.is_ascii_digit()) {
            return Some(clean.to_owned());
        }
    }
    None
}

#[must_use]
pub fn extract_tiktok_json_from_html(html: &str) -> Option<Value> {
    for marker in [
        r#"id="__UNIVERSAL_DATA_FOR_REHYDRATION__""#,
        r#"id="SIGI_STATE""#,
    ] {
        if let Some(idx) = html.find(marker)
            && let Some(gt) = html[idx..].find('>')
            && let Some(json_slice) = slice_balanced_json_value(&html[idx + gt + 1..], '{', '}')
            && let Ok(val) = serde_json::from_str::<Value>(json_slice)
        {
            return Some(val);
        }
    }
    None
}

pub fn parse_tiktok_data(
    fallback_id: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    let item = root
        .pointer("/__DEFAULT_SCOPE__/webapp.video-detail/itemInfo/itemStruct")
        .or_else(|| {
            root.get("ItemModule")
                .and_then(Value::as_object)
                .and_then(|m| m.values().next())
        })
        .ok_or_else(|| ExtractError::Unavailable {
            extractor: "tiktok",
            reason: "TikTok video metadata not found in page payload".into(),
        })?;

    let id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(fallback_id)
        .to_owned();
    let desc = item
        .get("desc")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let title = desc.clone().unwrap_or_else(|| format!("TikTok video {id}"));
    let uploader = item
        .pointer("/author/nickname")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = item
        .pointer("/author/uniqueId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let view_count = item.pointer("/stats/playCount").and_then(Value::as_u64);
    let like_count = item.pointer("/stats/diggCount").and_then(Value::as_u64);

    let video = item.get("video").unwrap_or(&Value::Null);
    let duration = video.get("duration").and_then(Value::as_f64);
    let width = video.get("width").and_then(Value::as_u64).map(|n| n as u32);
    let height = video
        .get("height")
        .and_then(Value::as_u64)
        .map(|n| n as u32);

    let mut thumbnails = Vec::new();
    if let Some(cover) = video
        .get("originCover")
        .or_else(|| video.get("cover"))
        .and_then(Value::as_str)
    {
        thumbnails.push(Thumbnail {
            url: cover.to_owned(),
            ..Default::default()
        });
    }

    let mut formats = Vec::new();
    if let Some(bitrates) = video.get("bitrateInfo").and_then(Value::as_array) {
        for (idx, br) in bitrates.iter().enumerate() {
            let play = br.get("PlayAddr").unwrap_or(&Value::Null);
            let Some(stream_url) = play
                .pointer("/UrlList/0")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
            else {
                continue;
            };
            let b_width = play
                .get("Width")
                .and_then(Value::as_u64)
                .map(|n| n as u32)
                .or(width);
            let b_height = play
                .get("Height")
                .and_then(Value::as_u64)
                .map(|n| n as u32)
                .or(height);
            let tbr = br
                .get("Bitrate")
                .and_then(Value::as_f64)
                .map(|b| b / 1000.0);
            let gear = br
                .get("GearName")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let vcodec = br
                .get("CodecType")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| Some("h264".into()));

            formats.push(Format {
                format_id: gear.clone().unwrap_or_else(|| format!("mp4-{idx}")),
                format_note: gear,
                ext: "mp4".into(),
                url: stream_url.to_owned(),
                protocol: Protocol::Http,
                width: b_width,
                height: b_height,
                vcodec,
                acodec: Some("aac".into()),
                tbr,
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    }

    for (key, fmt_id) in [("downloadAddr", "download"), ("playAddr", "play")] {
        if let Some(u) = video.get(key).and_then(Value::as_str)
            && !u.is_empty()
            && !formats.iter().any(|f| f.url == u)
        {
            formats.push(Format {
                format_id: fmt_id.into(),
                ext: "mp4".into(),
                url: u.to_owned(),
                protocol: Protocol::Http,
                width,
                height,
                vcodec: Some("h264".into()),
                acodec: Some("aac".into()),
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "tiktok",
            message: format!("no playable video URLs found for TikTok '{id}'"),
        });
    }

    Ok(MediaInfo {
        id,
        extractor: "tiktok".into(),
        extractor_key: "TikTok".into(),
        title,
        description: desc,
        uploader,
        uploader_id,
        duration,
        view_count,
        like_count,
        webpage_url: original_url.to_owned(),
        original_url: original_url.to_owned(),
        ext: "mp4".into(),
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_parses_tiktok_rehydration_fixture() {
        let html = r#"<!doctype html><html><body>
        <script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">
        {
            "__DEFAULT_SCOPE__": {
                "webapp.video-detail": {
                    "itemInfo": {
                        "itemStruct": {
                            "id": "7345678901234567890",
                            "desc": "Rust speedrun #coding",
                            "author": { "uniqueId": "ferris_dev", "nickname": "Ferris" },
                            "stats": { "playCount": 50000, "diggCount": 4200 },
                            "video": {
                                "duration": 15,
                                "width": 1080,
                                "height": 1920,
                                "originCover": "https://p16.tiktokcdn.com/cover.jpg",
                                "playAddr": "https://v16.tiktokcdn.com/play.mp4",
                                "bitrateInfo": [
                                    {
                                        "GearName": "normal_1080_0",
                                        "Bitrate": 2400000,
                                        "CodecType": "h264",
                                        "PlayAddr": {
                                            "Width": 1080,
                                            "Height": 1920,
                                            "UrlList": ["https://v16.tiktokcdn.com/hd.mp4"]
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            }
        }
        </script></body></html>"#;

        let u = Url::parse("https://www.tiktok.com/@ferris_dev/video/7345678901234567890").unwrap();
        assert_eq!(
            extract_tiktok_video_id(&u).as_deref(),
            Some("7345678901234567890")
        );

        let data = extract_tiktok_json_from_html(html).unwrap();
        let info = parse_tiktok_data("fallback", u.as_str(), &data, &BTreeMap::new()).unwrap();
        assert_eq!(info.title, "Rust speedrun #coding");
        assert_eq!(info.uploader.as_deref(), Some("Ferris"));
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].format_id, "normal_1080_0");
        assert_eq!(info.formats[0].height, Some(1920));
    }
}
