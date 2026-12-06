use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::generic::parse_html_media;
use crate::extractors::manifest_util::slice_balanced_json_value;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const INSTAGRAM_HOSTS: &[&str] = &["instagram.com", "instagr.am"];
const IG_APP_ID: &str = "936619743392459";

#[derive(Debug, Default)]
pub struct InstagramExtractor;

impl InstagramExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for InstagramExtractor {
    fn name(&self) -> &'static str {
        "instagram"
    }

    fn hosts(&self) -> &'static [&'static str] {
        INSTAGRAM_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        extract_ig_shortcode(url).is_some()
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
            let shortcode =
                extract_ig_shortcode(url).ok_or_else(|| ExtractError::ExtractionFailed {
                    extractor: "instagram",
                    message: format!("could not extract Instagram shortcode from '{url}'"),
                })?;

            let mut headers = options.extra_headers.clone();
            headers
                .entry("X-IG-App-ID".into())
                .or_insert_with(|| IG_APP_ID.to_owned());
            headers
                .entry("Referer".into())
                .or_insert_with(|| "https://www.instagram.com/".to_owned());

            // Authenticated cookie adapter: pass CSRF token from cookie jar when logged in
            if let Some(csrf) = http.cookie_value("https://www.instagram.com", "csrftoken") {
                headers.entry("X-CSRFToken".into()).or_insert(csrf);
            }

            let api_url = format!("https://www.instagram.com/p/{shortcode}/?__a=1&__d=dis");
            if let Ok(json) = http.get_json::<Value>(&api_url, &headers, cancel).await
                && let Ok(info) = parse_ig_media_json(&shortcode, url.as_str(), &json, &headers)
            {
                return Ok(ExtractResult::Video(Box::new(info)));
            }

            let page_url = format!("https://www.instagram.com/p/{shortcode}/");
            let html = http.get_text(&page_url, &headers, cancel).await?;
            if let Some(embedded) = extract_ig_embedded_json(&html)
                && let Ok(info) = parse_ig_media_json(&shortcode, url.as_str(), &embedded, &headers)
            {
                return Ok(ExtractResult::Video(Box::new(info)));
            }

            let mut fallback = parse_html_media(url, &html, &headers)?;
            fallback.id = shortcode;
            fallback.extractor = "instagram".into();
            fallback.extractor_key = "Instagram".into();
            Ok(ExtractResult::Video(Box::new(fallback)))
        })
    }
}

#[must_use]
pub fn extract_ig_shortcode(url: &Url) -> Option<String> {
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() >= 2 && matches!(segs[0], "p" | "reel" | "reels" | "tv") {
        let code = segs[1];
        if !code.is_empty() {
            return Some(code.to_owned());
        }
    }
    None
}

fn extract_ig_embedded_json(html: &str) -> Option<Value> {
    static EMBED_RE: OnceLock<Regex> = OnceLock::new();
    let re = EMBED_RE.get_or_init(|| {
        Regex::new(r#"(?s)"xdt_api__v1__media__shortcode__web_info"\s*:\s*(\{)"#)
            .expect("valid ig regex")
    });
    if let Some(m) = re.captures(html).and_then(|c| c.get(1))
        && let Some(slice) = slice_balanced_json_value(&html[m.start()..], '{', '}')
        && let Ok(val) = serde_json::from_str::<Value>(slice)
    {
        return Some(val);
    }
    None
}

pub fn parse_ig_media_json(
    shortcode: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    let item = root
        .pointer("/items/0")
        .or_else(|| root.pointer("/graphql/shortcode_media"))
        .unwrap_or(root);

    let id = item
        .get("code")
        .or_else(|| item.get("shortcode"))
        .and_then(Value::as_str)
        .unwrap_or(shortcode)
        .to_owned();
    let caption = item
        .pointer("/caption/text")
        .or_else(|| item.pointer("/edge_media_to_caption/edges/0/node/text"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let title = caption
        .as_deref()
        .and_then(|c| c.lines().next())
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("Instagram {id}"), str::to_owned);
    let uploader = item
        .pointer("/user/full_name")
        .or_else(|| item.pointer("/owner/full_name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = item
        .pointer("/user/username")
        .or_else(|| item.pointer("/owner/username"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let duration = item.get("video_duration").and_then(Value::as_f64);
    let view_count = item
        .get("play_count")
        .or_else(|| item.get("video_view_count"))
        .and_then(Value::as_u64);
    let like_count = item.get("like_count").and_then(Value::as_u64);

    let mut thumbnails = Vec::new();
    if let Some(cands) = item
        .pointer("/image_versions2/candidates")
        .and_then(Value::as_array)
    {
        for c in cands {
            if let Some(u) = c.get("url").and_then(Value::as_str) {
                thumbnails.push(Thumbnail {
                    url: u.to_owned(),
                    width: c.get("width").and_then(Value::as_u64).map(|n| n as u32),
                    height: c.get("height").and_then(Value::as_u64).map(|n| n as u32),
                    ..Default::default()
                });
            }
        }
    }

    let mut formats = Vec::new();
    if let Some(versions) = item.get("video_versions").and_then(Value::as_array) {
        for (idx, v) in versions.iter().enumerate() {
            let Some(stream_url) = v.get("url").and_then(Value::as_str) else {
                continue;
            };
            let width = v.get("width").and_then(Value::as_u64).map(|n| n as u32);
            let height = v.get("height").and_then(Value::as_u64).map(|n| n as u32);
            formats.push(Format {
                format_id: format!("ig-{idx}"),
                ext: "mp4".into(),
                url: stream_url.to_owned(),
                protocol: Protocol::Http,
                width,
                height,
                vcodec: Some("h264".into()),
                acodec: Some("aac".into()),
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    } else if let Some(u) = item.get("video_url").and_then(Value::as_str) {
        formats.push(Format {
            format_id: "ig-0".into(),
            ext: "mp4".into(),
            url: u.to_owned(),
            protocol: Protocol::Http,
            vcodec: Some("h264".into()),
            acodec: Some("aac".into()),
            http_headers: headers.clone(),
            ..Default::default()
        });
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "instagram",
            message: format!("no video streams found for Instagram '{id}'"),
        });
    }

    Ok(MediaInfo {
        id,
        extractor: "instagram".into(),
        extractor_key: "Instagram".into(),
        title,
        description: caption,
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
    fn extracts_shortcodes_and_parses_ig_fixture() {
        let u = Url::parse("https://www.instagram.com/reel/C5xyz123AbC/").unwrap();
        assert_eq!(extract_ig_shortcode(&u).as_deref(), Some("C5xyz123AbC"));

        let fixture = serde_json::json!({
            "items": [{
                "code": "C5xyz123AbC",
                "caption": { "text": "Reel Title\nSecond line" },
                "user": { "username": "creator", "full_name": "Creator Name" },
                "video_duration": 22.4,
                "play_count": 1500,
                "image_versions2": {
                    "candidates": [{ "url": "https://scontent.cdninstagram.com/t.jpg", "width": 720, "height": 1280 }]
                },
                "video_versions": [{
                    "url": "https://scontent.cdninstagram.com/v.mp4",
                    "width": 720,
                    "height": 1280
                }]
            }]
        });
        let info =
            parse_ig_media_json("C5xyz123AbC", u.as_str(), &fixture, &BTreeMap::new()).unwrap();
        assert_eq!(info.title, "Reel Title");
        assert_eq!(info.uploader_id.as_deref(), Some("creator"));
        assert_eq!(info.formats[0].height, Some(1280));
    }
}
