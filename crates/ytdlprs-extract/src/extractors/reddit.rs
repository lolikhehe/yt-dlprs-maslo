use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::manifest_util::{expand_dash_formats, expand_hls_formats};
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const REDDIT_HOSTS: &[&str] = &["reddit.com", "old.reddit.com", "v.redd.it", "redd.it"];

#[derive(Debug, Default)]
pub struct RedditExtractor;

impl RedditExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for RedditExtractor {
    fn name(&self) -> &'static str {
        "reddit"
    }

    fn hosts(&self) -> &'static [&'static str] {
        REDDIT_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return false;
        };
        let stripped = host.strip_prefix("www.").unwrap_or(&host);
        if !REDDIT_HOSTS.contains(&stripped) && !stripped.ends_with(".reddit.com") {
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
            let mut headers = options.extra_headers.clone();
            headers
                .entry("Accept".into())
                .or_insert_with(|| "application/json".to_owned());

            let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
            if host == "v.redd.it" {
                return extract_direct_vreddit(url, http, options, &headers, cancel).await;
            }

            let json_url = build_reddit_json_url(url)?;
            let root: Value = http.get_json(&json_url, &headers, cancel).await?;
            let (mut info, dash_url, hls_url, fallback_audio_candidates) =
                parse_reddit_post_json(url.as_str(), &root, &headers)?;

            if !options.skip_dash_manifest
                && let Some(dash) = dash_url
            {
                let expanded = expand_dash_formats(&dash, "dash", &headers, http, cancel).await;
                info.formats.extend(expanded);
            }

            if !options.skip_hls_manifest
                && let Some(hls) = hls_url
            {
                let expanded =
                    expand_hls_formats(&hls, "hls", "mp4", false, &headers, http, cancel).await;
                if expanded.is_empty() {
                    info.formats.push(Format {
                        format_id: "hls-0".into(),
                        ext: "mp4".into(),
                        url: hls.clone(),
                        protocol: Protocol::Hls,
                        manifest_url: Some(hls),
                        http_headers: headers.clone(),
                        ..Default::default()
                    });
                } else {
                    info.formats.extend(expanded);
                }
            }

            // If DASH expansion yielded no audio track, probe standard v.redd.it paired audio URLs
            if !info.formats.iter().any(Format::has_audio) {
                for (fmt_id, audio_url) in fallback_audio_candidates {
                    if let Ok(head) = http.head(&audio_url, &headers, cancel).await {
                        info.formats.push(Format {
                            format_id: fmt_id,
                            ext: "m4a".into(),
                            url: head.final_url,
                            protocol: Protocol::Http,
                            vcodec: Some("none".into()),
                            acodec: Some("aac".into()),
                            filesize: head.content_length,
                            http_headers: headers.clone(),
                            ..Default::default()
                        });
                        break;
                    }
                }
            }

            if info.formats.is_empty() {
                return Err(ExtractError::ExtractionFailed {
                    extractor: "reddit",
                    message: format!("no playable video formats found on '{url}'"),
                });
            }

            Ok(ExtractResult::Video(Box::new(info)))
        })
    }
}

async fn extract_direct_vreddit(
    url: &Url,
    http: &HttpClient,
    options: &ExtractOptions,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) -> Result<ExtractResult, ExtractError> {
    let vid_id = url
        .path_segments()
        .and_then(|mut s| s.find(|seg| !seg.is_empty()))
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "reddit",
            message: format!("missing v.redd.it video ID in '{url}'"),
        })?
        .to_owned();

    let mut formats = Vec::new();
    let dash_url = format!("https://v.redd.it/{vid_id}/DASHPlaylist.mpd");
    if !options.skip_dash_manifest {
        formats.extend(expand_dash_formats(&dash_url, "dash", headers, http, cancel).await);
    }

    let hls_url = format!("https://v.redd.it/{vid_id}/HLSPlaylist.m3u8");
    if !options.skip_hls_manifest {
        formats
            .extend(expand_hls_formats(&hls_url, "hls", "mp4", false, headers, http, cancel).await);
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "reddit",
            message: format!("could not extract formats for v.redd.it/{vid_id}"),
        });
    }

    Ok(ExtractResult::Video(Box::new(MediaInfo {
        id: vid_id.clone(),
        extractor: "reddit".into(),
        extractor_key: "RedditR".into(),
        title: vid_id,
        webpage_url: url.to_string(),
        original_url: url.to_string(),
        ext: "mp4".into(),
        formats,
        http_headers: headers.clone(),
        ..Default::default()
    })))
}

pub fn build_reddit_json_url(url: &Url) -> Result<String, ExtractError> {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if host == "redd.it" || host == "www.redd.it" {
        let post_id = url
            .path_segments()
            .and_then(|mut s| s.find(|seg| !seg.is_empty()))
            .ok_or_else(|| ExtractError::ExtractionFailed {
                extractor: "reddit",
                message: format!("missing post ID in redd.it URL '{url}'"),
            })?;
        return Ok(format!(
            "https://www.reddit.com/comments/{post_id}.json?raw_json=1"
        ));
    }

    let mut parsed = url.clone();
    parsed.set_host(Some("www.reddit.com")).ok();
    let clean_path = parsed.path().trim_end_matches('/');
    let json_path = if std::path::Path::new(clean_path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        clean_path.to_owned()
    } else {
        format!("{clean_path}.json")
    };
    parsed.set_path(&json_path);
    parsed.set_query(Some("raw_json=1"));
    Ok(parsed.to_string())
}

#[allow(clippy::type_complexity)]
pub fn parse_reddit_post_json(
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<
    (
        MediaInfo,
        Option<String>,
        Option<String>,
        Vec<(String, String)>,
    ),
    ExtractError,
> {
    let post = root
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|listing| listing.pointer("/data/children/0/data"))
        .or_else(|| root.pointer("/data/children/0/data"))
        .unwrap_or(root);

    let id = post
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("reddit")
        .to_owned();
    let title = post
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let uploader = post
        .get("author")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let description = post
        .get("selftext")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let like_count = post.get("ups").and_then(Value::as_u64);

    let mut thumbnails = Vec::new();
    if let Some(thumb) = post.get("thumbnail").and_then(Value::as_str)
        && thumb.starts_with("http")
    {
        thumbnails.push(Thumbnail {
            url: thumb.to_owned(),
            ..Default::default()
        });
    }

    let reddit_video =
        extract_reddit_video_obj(post).ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "reddit",
            message: format!("post '{id}' does not contain a reddit_video payload"),
        })?;

    let duration = reddit_video.get("duration").and_then(Value::as_f64);
    let width = reddit_video
        .get("width")
        .and_then(Value::as_u64)
        .map(|n| n as u32);
    let height = reddit_video
        .get("height")
        .and_then(Value::as_u64)
        .map(|n| n as u32);
    let is_gif = reddit_video
        .get("is_gif")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_audio = reddit_video
        .get("has_audio")
        .and_then(Value::as_bool)
        .unwrap_or(!is_gif);

    let dash_url = reddit_video
        .get("dash_url")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let hls_url = reddit_video
        .get("hls_url")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut formats = Vec::new();
    let mut audio_candidates = Vec::new();

    if let Some(fallback) = reddit_video.get("fallback_url").and_then(Value::as_str) {
        formats.push(Format {
            format_id: "fallback".into(),
            ext: "mp4".into(),
            url: fallback.to_owned(),
            protocol: Protocol::Http,
            width,
            height,
            vcodec: Some("h264".into()),
            acodec: Some("none".into()),
            http_headers: headers.clone(),
            ..Default::default()
        });

        if has_audio && let Some(base) = fallback.rsplit_once('/').map(|(dir, _)| dir) {
            audio_candidates.push(("audio-128".into(), format!("{base}/DASH_AUDIO_128.mp4")));
            audio_candidates.push(("audio-64".into(), format!("{base}/DASH_AUDIO_64.mp4")));
            audio_candidates.push(("audio-legacy".into(), format!("{base}/DASH_audio.mp4")));
        }
    }

    let info = MediaInfo {
        id,
        extractor: "reddit".into(),
        extractor_key: "RedditR".into(),
        title,
        description,
        uploader,
        duration,
        like_count,
        webpage_url: original_url.to_owned(),
        original_url: original_url.to_owned(),
        ext: "mp4".into(),
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    };

    Ok((info, dash_url, hls_url, audio_candidates))
}

fn extract_reddit_video_obj(post: &Value) -> Option<&Value> {
    post.pointer("/secure_media/reddit_video")
        .or_else(|| post.pointer("/media/reddit_video"))
        .or_else(|| post.pointer("/crosspost_parent_list/0/secure_media/reddit_video"))
        .or_else(|| post.pointer("/crosspost_parent_list/0/media/reddit_video"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_reddit_json_urls() {
        assert_eq!(
            build_reddit_json_url(&Url::parse("https://redd.it/abc123").unwrap()).unwrap(),
            "https://www.reddit.com/comments/abc123.json?raw_json=1"
        );
        assert_eq!(
            build_reddit_json_url(
                &Url::parse("https://old.reddit.com/r/rust/comments/xyz789/cool_demo/").unwrap()
            )
            .unwrap(),
            "https://www.reddit.com/r/rust/comments/xyz789/cool_demo.json?raw_json=1"
        );
    }

    #[test]
    fn parses_reddit_post_json_with_crosspost_fallback() {
        let fixture = serde_json::json!([
            {
                "data": {
                    "children": [
                        {
                            "data": {
                                "id": "xyz789",
                                "title": "Rust Compiler Speedup",
                                "author": "ferris",
                                "ups": 9001,
                                "thumbnail": "https://b.thumbs.redditmedia.com/thumb.jpg",
                                "crosspost_parent_list": [
                                    {
                                        "secure_media": {
                                            "reddit_video": {
                                                "fallback_url": "https://v.redd.it/vid42/DASH_720.mp4?source=fallback",
                                                "dash_url": "https://v.redd.it/vid42/DASHPlaylist.mpd",
                                                "hls_url": "https://v.redd.it/vid42/HLSPlaylist.m3u8",
                                                "width": 1280,
                                                "height": 720,
                                                "duration": 45,
                                                "is_gif": false
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    ]
                }
            },
            { "data": { "children": [] } }
        ]);

        let (info, dash, hls, audio_cands) = parse_reddit_post_json(
            "https://www.reddit.com/r/rust/comments/xyz789/rust_compiler_speedup/",
            &fixture,
            &BTreeMap::new(),
        )
        .unwrap();

        assert_eq!(info.id, "xyz789");
        assert_eq!(info.title, "Rust Compiler Speedup");
        assert_eq!(info.uploader.as_deref(), Some("ferris"));
        assert_eq!(info.duration, Some(45.0));
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].height, Some(720));
        assert_eq!(
            dash.as_deref(),
            Some("https://v.redd.it/vid42/DASHPlaylist.mpd")
        );
        assert_eq!(
            hls.as_deref(),
            Some("https://v.redd.it/vid42/HLSPlaylist.m3u8")
        );
        assert_eq!(
            audio_cands[0].1,
            "https://v.redd.it/vid42/DASH_AUDIO_128.mp4"
        );
    }
}
