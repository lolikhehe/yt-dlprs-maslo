use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::manifest_util::expand_hls_formats;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const DAILYMOTION_HOSTS: &[&str] = &["dailymotion.com", "dai.ly"];

#[derive(Debug, Default)]
pub struct DailymotionExtractor;

impl DailymotionExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for DailymotionExtractor {
    fn name(&self) -> &'static str {
        "dailymotion"
    }

    fn hosts(&self) -> &'static [&'static str] {
        DAILYMOTION_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        extract_dailymotion_id(url).is_some()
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
            let video_id =
                extract_dailymotion_id(url).ok_or_else(|| ExtractError::ExtractionFailed {
                    extractor: "dailymotion",
                    message: format!("could not extract Dailymotion video ID from '{url}'"),
                })?;

            let meta_url = format!("https://www.dailymotion.com/player/metadata/video/{video_id}");
            let meta: Value = http
                .get_json(&meta_url, &options.extra_headers, cancel)
                .await?;

            let (mut info, hls_urls) =
                parse_dailymotion_metadata(&video_id, url.as_str(), &meta, &options.extra_headers)?;

            if !options.skip_hls_manifest {
                for hls_url in hls_urls {
                    let expanded = expand_hls_formats(
                        &hls_url,
                        "hls",
                        "mp4",
                        false,
                        &options.extra_headers,
                        http,
                        cancel,
                    )
                    .await;
                    if expanded.is_empty() {
                        info.formats.push(Format {
                            format_id: "hls-auto".into(),
                            ext: "mp4".into(),
                            url: hls_url.clone(),
                            protocol: Protocol::Hls,
                            manifest_url: Some(hls_url),
                            http_headers: options.extra_headers.clone(),
                            ..Default::default()
                        });
                    } else {
                        info.formats.extend(expanded);
                    }
                }
            }

            if info.formats.is_empty() {
                return Err(ExtractError::ExtractionFailed {
                    extractor: "dailymotion",
                    message: format!("no playable formats found for '{video_id}'"),
                });
            }

            Ok(ExtractResult::Video(Box::new(info)))
        })
    }
}

#[must_use]
pub fn extract_dailymotion_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let stripped = host.strip_prefix("www.").unwrap_or(&host);
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();

    if stripped == "dai.ly" {
        return segs.first().map(|s| (*s).to_owned());
    }
    if (stripped == "dailymotion.com" || stripped.ends_with(".dailymotion.com"))
        && let Some(pos) = segs.iter().position(|&s| s == "video")
        && let Some(id) = segs.get(pos + 1)
    {
        let clean = id.split('_').next().unwrap_or(id);
        if !clean.is_empty() {
            return Some(clean.to_owned());
        }
    }
    None
}

pub fn parse_dailymotion_metadata(
    video_id: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<(MediaInfo, Vec<String>), ExtractError> {
    if let Some(err_msg) = root.pointer("/error/title").and_then(Value::as_str) {
        return Err(ExtractError::Unavailable {
            extractor: "dailymotion",
            reason: err_msg.to_owned(),
        });
    }

    let id = root
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(video_id)
        .to_owned();
    let title = root
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let duration = root.get("duration").and_then(Value::as_f64);
    let uploader = root
        .pointer("/owner/screenname")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = root
        .pointer("/owner/username")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut thumbnails = Vec::new();
    if let Some(posters) = root.get("posters").and_then(Value::as_object) {
        for (k, v) in posters {
            if let Some(u) = v.as_str() {
                thumbnails.push(Thumbnail {
                    id: Some(k.clone()),
                    url: u.to_owned(),
                    height: k.parse::<u32>().ok(),
                    ..Default::default()
                });
            }
        }
    }

    let mut formats = Vec::new();
    let mut hls_urls = Vec::new();
    if let Some(qualities) = root.get("qualities").and_then(Value::as_object) {
        for (q_key, arr_val) in qualities {
            let Some(arr) = arr_val.as_array() else {
                continue;
            };
            for (idx, item) in arr.iter().enumerate() {
                let Some(stream_url) = item.get("url").and_then(Value::as_str) else {
                    continue;
                };
                let mime = item.get("type").and_then(Value::as_str).unwrap_or("");
                if mime.contains("mpegURL") || q_key == "auto" {
                    hls_urls.push(stream_url.to_owned());
                } else {
                    let height = q_key.parse::<u32>().ok();
                    formats.push(Format {
                        format_id: format!("http-{q_key}-{idx}"),
                        format_note: Some(format!("{q_key}p")),
                        ext: "mp4".into(),
                        url: stream_url.to_owned(),
                        protocol: Protocol::Http,
                        height,
                        vcodec: Some("h264".into()),
                        acodec: Some("aac".into()),
                        http_headers: headers.clone(),
                        ..Default::default()
                    });
                }
            }
        }
    }

    let info = MediaInfo {
        id,
        extractor: "dailymotion".into(),
        extractor_key: "Dailymotion".into(),
        title,
        uploader,
        uploader_id,
        duration,
        webpage_url: original_url.to_owned(),
        original_url: original_url.to_owned(),
        ext: "mp4".into(),
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    };

    Ok((info, hls_urls))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_ids_and_parses_dailymotion_fixture() {
        let u1 = Url::parse("https://www.dailymotion.com/video/x8abc12_demo").unwrap();
        let u2 = Url::parse("https://dai.ly/x8abc12").unwrap();
        assert_eq!(extract_dailymotion_id(&u1).as_deref(), Some("x8abc12"));
        assert_eq!(extract_dailymotion_id(&u2).as_deref(), Some("x8abc12"));

        let fixture = serde_json::json!({
            "id": "x8abc12",
            "title": "Dailymotion Sample",
            "duration": 95,
            "owner": { "screenname": "ChannelName", "username": "channel_user" },
            "posters": { "720": "https://s1.dmcdn.net/v/720.jpg" },
            "qualities": {
                "auto": [{ "type": "application/x-mpegURL", "url": "https://www.dailymotion.com/cdn/manifest/video/x8abc12.m3u8" }],
                "720": [{ "type": "video/mp4", "url": "https://proxy.dmcdn.net/720.mp4" }]
            }
        });
        let (info, hls) =
            parse_dailymotion_metadata("x8abc12", u1.as_str(), &fixture, &BTreeMap::new()).unwrap();
        assert_eq!(info.title, "Dailymotion Sample");
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].height, Some(720));
        assert_eq!(hls.len(), 1);
    }
}
