use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::manifest_util::{
    expand_dash_formats, expand_hls_formats, slice_balanced_json_value,
};
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const VIMEO_HOSTS: &[&str] = &["vimeo.com", "player.vimeo.com"];

#[derive(Debug, Default)]
pub struct VimeoExtractor;

impl VimeoExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for VimeoExtractor {
    fn name(&self) -> &'static str {
        "vimeo"
    }

    fn hosts(&self) -> &'static [&'static str] {
        VIMEO_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        extract_vimeo_id(url).is_some()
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
            let video_id = extract_vimeo_id(url).ok_or_else(|| ExtractError::ExtractionFailed {
                extractor: "vimeo",
                message: format!("could not extract Vimeo video ID from '{url}'"),
            })?;

            let mut headers = options.extra_headers.clone();
            headers
                .entry("Referer".into())
                .or_insert_with(|| "https://vimeo.com/".to_owned());

            let config_url = format!("https://player.vimeo.com/video/{video_id}/config");
            let config = if let Ok(val) =
                http.get_json::<Value>(&config_url, &headers, cancel).await
            {
                val
            } else {
                let page_url = format!("https://vimeo.com/{video_id}");
                let html = http.get_text(&page_url, &headers, cancel).await?;
                if let Some(discovered) = extract_config_url_from_html(&html) {
                    http.get_json::<Value>(&discovered, &headers, cancel)
                        .await?
                } else if let Some(embedded) = extract_embedded_config_from_html(&html) {
                    embedded
                } else {
                    return Err(ExtractError::ExtractionFailed {
                        extractor: "vimeo",
                        message: format!("could not fetch Vimeo player config for '{video_id}'"),
                    });
                }
            };

            let (mut info, hls_urls, dash_urls) =
                parse_vimeo_config(&video_id, url.as_str(), &config, &headers)?;

            if !options.skip_hls_manifest {
                for (cdn, hls_url) in hls_urls {
                    let expanded = expand_hls_formats(
                        &hls_url,
                        &format!("hls-{cdn}"),
                        "mp4",
                        false,
                        &headers,
                        http,
                        cancel,
                    )
                    .await;
                    if expanded.is_empty() {
                        info.formats.push(Format {
                            format_id: format!("hls-{cdn}"),
                            ext: "mp4".into(),
                            url: hls_url.clone(),
                            protocol: Protocol::Hls,
                            manifest_url: Some(hls_url),
                            http_headers: headers.clone(),
                            ..Default::default()
                        });
                    } else {
                        info.formats.extend(expanded);
                    }
                }
            }

            if !options.skip_dash_manifest {
                for (cdn, dash_url) in dash_urls {
                    if dash_url.contains(".mpd") {
                        let expanded = expand_dash_formats(
                            &dash_url,
                            &format!("dash-{cdn}"),
                            &headers,
                            http,
                            cancel,
                        )
                        .await;
                        info.formats.extend(expanded);
                    }
                }
            }

            if info.formats.is_empty() {
                return Err(ExtractError::ExtractionFailed {
                    extractor: "vimeo",
                    message: format!("no playable formats found for Vimeo video '{video_id}'"),
                });
            }

            Ok(ExtractResult::Video(Box::new(info)))
        })
    }
}

#[must_use]
pub fn extract_vimeo_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let stripped = host.strip_prefix("www.").unwrap_or(&host);
    if stripped != "vimeo.com" && stripped != "player.vimeo.com" {
        return None;
    }

    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();

    if stripped == "player.vimeo.com" {
        if segments.len() >= 2 && segments[0] == "video" && is_numeric_id(segments[1]) {
            return Some(segments[1].to_owned());
        }
        return None;
    }

    // Standard vimeo.com/<id>, vimeo.com/video/<id>, vimeo.com/channels/<name>/<id>, etc.
    for seg in segments.iter().rev() {
        if is_numeric_id(seg) {
            return Some((*seg).to_owned());
        }
    }
    None
}

fn is_numeric_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn extract_config_url_from_html(html: &str) -> Option<String> {
    static CONFIG_URL_RE: OnceLock<Regex> = OnceLock::new();
    let re = CONFIG_URL_RE.get_or_init(|| {
        Regex::new(r#""config_url"\s*:\s*"([^"]+)""#).expect("valid config_url regex")
    });
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().replace("\\/", "/"))
}

fn extract_embedded_config_from_html(html: &str) -> Option<Value> {
    for marker in ["window.vimeo.clip_page_config = ", "var config = "] {
        if let Some(idx) = html.find(marker)
            && let Some(json_slice) =
                slice_balanced_json_value(&html[idx + marker.len()..], '{', '}')
            && let Ok(val) = serde_json::from_str::<Value>(json_slice)
        {
            return Some(val);
        }
    }
    None
}

#[allow(clippy::type_complexity)]
pub fn parse_vimeo_config(
    video_id: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<(MediaInfo, Vec<(String, String)>, Vec<(String, String)>), ExtractError> {
    let video = root.get("video").unwrap_or(root);
    let title = video
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(video_id)
        .to_owned();
    let duration = video.get("duration").and_then(Value::as_f64);
    let uploader = video
        .pointer("/owner/name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = video.pointer("/owner/id").and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    });
    let webpage_url = video
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or(original_url)
        .to_owned();

    let mut thumbnails = Vec::new();
    if let Some(thumbs) = video.get("thumbs").and_then(Value::as_object) {
        for (key, val) in thumbs {
            if let Some(thumb_url) = val.as_str() {
                let width = key.parse::<u32>().ok();
                thumbnails.push(Thumbnail {
                    id: Some(key.clone()),
                    url: thumb_url.to_owned(),
                    width,
                    ..Default::default()
                });
            }
        }
    }

    let mut formats = Vec::new();
    let files = root.pointer("/request/files").unwrap_or(&Value::Null);

    if let Some(progressive) = files.get("progressive").and_then(Value::as_array) {
        for (idx, item) in progressive.iter().enumerate() {
            let Some(stream_url) = item.get("url").and_then(Value::as_str) else {
                continue;
            };
            let width = item.get("width").and_then(Value::as_u64).map(|n| n as u32);
            let height = item.get("height").and_then(Value::as_u64).map(|n| n as u32);
            let fps = item.get("fps").and_then(Value::as_f64);
            let quality = item
                .get("quality")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mime = item
                .get("mime")
                .and_then(Value::as_str)
                .unwrap_or("video/mp4");
            let ext = if mime.contains("webm") { "webm" } else { "mp4" };
            let format_id = quality
                .as_ref()
                .map_or_else(|| format!("http-{idx}"), |q| format!("http-{q}"));

            formats.push(Format {
                format_id,
                format_note: quality,
                ext: ext.to_owned(),
                url: stream_url.to_owned(),
                protocol: Protocol::Http,
                width,
                height,
                fps,
                vcodec: Some("h264".into()),
                acodec: Some("aac".into()),
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    }

    let hls_urls = collect_cdn_urls(files.get("hls"));
    let dash_urls = collect_cdn_urls(files.get("dash"));

    let primary_ext = formats
        .first()
        .map_or_else(|| "mp4".to_owned(), |f| f.ext.clone());

    let info = MediaInfo {
        id: video_id.to_owned(),
        extractor: "vimeo".into(),
        extractor_key: "Vimeo".into(),
        title,
        uploader,
        uploader_id,
        duration,
        webpage_url,
        original_url: original_url.to_owned(),
        ext: primary_ext,
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    };

    Ok((info, hls_urls, dash_urls))
}

fn collect_cdn_urls(section: Option<&Value>) -> Vec<(String, String)> {
    let Some(section) = section else {
        return Vec::new();
    };
    let default_cdn = section.get("default_cdn").and_then(Value::as_str);
    let Some(cdns) = section.get("cdns").and_then(Value::as_object) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    if let Some(def) = default_cdn
        && let Some(u) = cdns
            .get(def)
            .and_then(|c| c.get("url"))
            .and_then(Value::as_str)
    {
        out.push((def.to_owned(), u.to_owned()));
        return out;
    }
    if let Some((cdn, obj)) = cdns.iter().next()
        && let Some(u) = obj.get("url").and_then(Value::as_str)
    {
        out.push((cdn.clone(), u.to_owned()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_vimeo_ids_from_various_urls() {
        let cases = [
            ("https://vimeo.com/76979871", Some("76979871")),
            (
                "https://player.vimeo.com/video/76979871?h=abc",
                Some("76979871"),
            ),
            (
                "https://vimeo.com/channels/staffpicks/76979871",
                Some("76979871"),
            ),
            ("https://vimeo.com/about", None),
        ];
        for (raw, expected) in cases {
            let u = Url::parse(raw).unwrap();
            assert_eq!(extract_vimeo_id(&u).as_deref(), expected, "url: {raw}");
        }
    }

    #[test]
    fn parses_vimeo_config_json_fixture() {
        let fixture = serde_json::json!({
            "video": {
                "id": 76_979_871,
                "title": "The New Vimeo Player",
                "duration": 62.5,
                "url": "https://vimeo.com/76979871",
                "owner": { "id": 152_184, "name": "Vimeo Staff" },
                "thumbs": {
                    "640": "https://i.vimeocdn.com/video/1_640.jpg",
                    "1280": "https://i.vimeocdn.com/video/1_1280.jpg"
                }
            },
            "request": {
                "files": {
                    "progressive": [
                        {
                            "url": "https://vod-progressive.akamaized.net/exp=1/720p.mp4",
                            "width": 1280,
                            "height": 720,
                            "fps": 30,
                            "quality": "720p",
                            "mime": "video/mp4"
                        },
                        {
                            "url": "https://vod-progressive.akamaized.net/exp=1/1080p.mp4",
                            "width": 1920,
                            "height": 1080,
                            "fps": 60,
                            "quality": "1080p",
                            "mime": "video/mp4"
                        }
                    ],
                    "hls": {
                        "default_cdn": "akfire_interconnect_quic",
                        "cdns": {
                            "akfire_interconnect_quic": {
                                "url": "https://vod-adaptive-ak.vimeocdn.com/playlist.m3u8"
                            }
                        }
                    }
                }
            }
        });

        let (info, hls, dash) = parse_vimeo_config(
            "76979871",
            "https://vimeo.com/76979871",
            &fixture,
            &BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(info.title, "The New Vimeo Player");
        assert_eq!(info.uploader.as_deref(), Some("Vimeo Staff"));
        assert_eq!(info.duration, Some(62.5));
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[1].format_id, "http-1080p");
        assert_eq!(info.formats[1].height, Some(1080));
        assert_eq!(info.thumbnails.len(), 2);
        assert_eq!(hls.len(), 1);
        assert_eq!(dash, []);
    }
}
