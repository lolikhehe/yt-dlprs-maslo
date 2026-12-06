use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::manifest_util::expand_hls_formats;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const TWITTER_HOSTS: &[&str] = &["x.com", "twitter.com", "fxtwitter.com", "vxtwitter.com"];
const TWITTER_WEB_BEARER: &str = "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const TWEET_RESULT_GQL: &str =
    "https://x.com/i/api/graphql/2ICD7E3 followers_placeholder/TweetResultByRestId";
const TWEET_BY_REST_ID_GQL: &str =
    "https://x.com/i/api/graphql/OoGjV8b2fR6tS3jW5H1L4w/TweetResultByRestId";

#[derive(Debug, Default)]
pub struct TwitterExtractor;

impl TwitterExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for TwitterExtractor {
    fn name(&self) -> &'static str {
        "twitter"
    }

    fn hosts(&self) -> &'static [&'static str] {
        TWITTER_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        extract_tweet_id(url).is_some()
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
            let _ = TWEET_RESULT_GQL;
            let tweet_id = extract_tweet_id(url).ok_or_else(|| ExtractError::ExtractionFailed {
                extractor: "twitter",
                message: format!("could not extract tweet ID from '{url}'"),
            })?;

            // Tier 1: Authenticated or guest-activated X/Twitter GraphQL API adapter
            let mut gql_headers = options.extra_headers.clone();
            gql_headers.insert("Authorization".into(), TWITTER_WEB_BEARER.to_owned());

            let ct0 = http
                .cookie_value("https://x.com", "ct0")
                .or_else(|| http.cookie_value("https://twitter.com", "ct0"));
            if let Some(csrf) = ct0 {
                gql_headers.insert("x-csrf-token".into(), csrf);
                gql_headers.insert("x-twitter-auth-type".into(), "OAuth2Session".into());
            } else if let Some(guest_tok) = fetch_guest_token(http, &gql_headers, cancel).await {
                gql_headers.insert("x-guest-token".into(), guest_tok);
            }

            let variables = json!({
                "tweetId": tweet_id,
                "withCommunity": false,
                "includePromotedContent": false,
                "withVoice": false
            });
            let features = json!({
                "creator_subscriptions_tweet_preview_api_enabled": true,
                "tweetypie_unmention_optimization_enabled": true,
                "responsive_web_edit_tweet_api_enabled": true,
                "graphql_is_translatable_rweb_tweet_is_translatable_enabled": true,
                "view_counts_everywhere_api_enabled": true,
                "longform_notetweets_consumption_enabled": true,
                "responsive_web_twitter_article_tweet_consumption_enabled": false,
                "freedom_of_speech_not_reach_fetch_enabled": true,
                "standardized_nudges_misinfo": true,
                "responsive_web_enhance_cards_enabled": false
            });
            let gql_url = format!(
                "{TWEET_BY_REST_ID_GQL}?variables={}&features={}",
                url::form_urlencoded::byte_serialize(variables.to_string().as_bytes())
                    .collect::<String>(),
                url::form_urlencoded::byte_serialize(features.to_string().as_bytes())
                    .collect::<String>()
            );

            if let Ok(resp) = http.get_json::<Value>(&gql_url, &gql_headers, cancel).await
                && let Ok(mut info) = parse_twitter_gql_response(
                    &tweet_id,
                    url.as_str(),
                    &resp,
                    &options.extra_headers,
                )
            {
                if !options.skip_hls_manifest {
                    expand_twitter_hls(&mut info, http, &options.extra_headers, cancel).await;
                }
                return Ok(ExtractResult::Video(Box::new(info)));
            }

            // Tier 2: fxtwitter public JSON fallback
            let fx_url = format!("https://api.fxtwitter.com/status/{tweet_id}");
            let fx_json: Value = http
                .get_json(&fx_url, &options.extra_headers, cancel)
                .await?;
            let mut info = parse_fxtwitter_response(
                &tweet_id,
                url.as_str(),
                &fx_json,
                &options.extra_headers,
            )?;
            if !options.skip_hls_manifest {
                expand_twitter_hls(&mut info, http, &options.extra_headers, cancel).await;
            }
            Ok(ExtractResult::Video(Box::new(info)))
        })
    }
}

async fn fetch_guest_token(
    http: &HttpClient,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) -> Option<String> {
    let body = json!({});
    let resp: Value = http
        .post_json(
            "https://api.twitter.com/1.1/guest/activate.json",
            &body,
            headers,
            cancel,
        )
        .await
        .ok()?;
    resp.get("guest_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn expand_twitter_hls(
    info: &mut MediaInfo,
    http: &HttpClient,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) {
    let hls_urls: Vec<String> = info
        .formats
        .iter()
        .filter(|f| f.protocol == Protocol::Hls)
        .map(|f| f.url.clone())
        .collect();
    for hls in hls_urls {
        let expanded = expand_hls_formats(&hls, "hls", "mp4", false, headers, http, cancel).await;
        info.formats.extend(expanded);
    }
}

#[must_use]
pub fn extract_tweet_id(url: &Url) -> Option<String> {
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if let Some(pos) = segs.iter().position(|&s| s == "status" || s == "statuses")
        && let Some(id) = segs.get(pos + 1)
        && !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_digit())
    {
        return Some((*id).to_owned());
    }
    None
}

pub fn parse_twitter_gql_response(
    tweet_id: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    let result = root
        .pointer("/data/tweetResult/result")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ExtractError::Unavailable {
            extractor: "twitter",
            reason: format!("tweet '{tweet_id}' not found in GraphQL payload"),
        })?;
    let tweet = result.get("tweet").unwrap_or(result);
    let legacy = tweet.get("legacy").unwrap_or(&Value::Null);

    let full_text = legacy
        .get("full_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let uploader = tweet
        .pointer("/core/user_results/result/legacy/name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = tweet
        .pointer("/core/user_results/result/legacy/screen_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let like_count = legacy.get("favorite_count").and_then(Value::as_u64);

    let media_items = legacy
        .pointer("/extended_entities/media")
        .or_else(|| legacy.pointer("/entities/media"))
        .and_then(Value::as_array)
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "twitter",
            message: format!("tweet '{tweet_id}' contains no media entities"),
        })?;

    let mut formats = Vec::new();
    let mut thumbnails = Vec::new();
    let mut duration: Option<f64> = None;

    for m in media_items {
        if let Some(thumb) = m.get("media_url_https").and_then(Value::as_str) {
            thumbnails.push(Thumbnail {
                url: thumb.to_owned(),
                ..Default::default()
            });
        }
        let Some(vinfo) = m.get("video_info") else {
            continue;
        };
        if duration.is_none() {
            duration = vinfo
                .get("duration_millis")
                .and_then(Value::as_f64)
                .map(|ms| ms / 1000.0);
        }
        if let Some(variants) = vinfo.get("variants").and_then(Value::as_array) {
            for (idx, var) in variants.iter().enumerate() {
                let Some(stream_url) = var.get("url").and_then(Value::as_str) else {
                    continue;
                };
                let ct = var
                    .get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("video/mp4");
                let is_hls = ct.contains("mpegURL");
                let bitrate = var
                    .get("bitrate")
                    .and_then(Value::as_f64)
                    .map(|b| b / 1000.0);
                formats.push(Format {
                    format_id: if is_hls {
                        format!("hls-{idx}")
                    } else {
                        format!("http-{idx}")
                    },
                    ext: "mp4".into(),
                    url: stream_url.to_owned(),
                    protocol: if is_hls {
                        Protocol::Hls
                    } else {
                        Protocol::Http
                    },
                    tbr: bitrate,
                    vcodec: Some("h264".into()),
                    acodec: Some("aac".into()),
                    http_headers: headers.clone(),
                    ..Default::default()
                });
            }
        }
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "twitter",
            message: format!("tweet '{tweet_id}' has no video variants"),
        });
    }

    let title = if full_text.is_empty() {
        format!("Tweet {tweet_id}")
    } else {
        full_text.lines().next().unwrap_or(&full_text).to_owned()
    };

    Ok(MediaInfo {
        id: tweet_id.to_owned(),
        extractor: "twitter".into(),
        extractor_key: "Twitter".into(),
        title,
        description: (!full_text.is_empty()).then_some(full_text),
        uploader,
        uploader_id,
        duration,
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

pub fn parse_fxtwitter_response(
    tweet_id: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    let tweet =
        root.get("tweet")
            .filter(|v| !v.is_null())
            .ok_or_else(|| ExtractError::Unavailable {
                extractor: "twitter",
                reason: format!("tweet '{tweet_id}' not found"),
            })?;
    let text = tweet.get("text").and_then(Value::as_str).unwrap_or("");
    let uploader = tweet
        .pointer("/author/name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = tweet
        .pointer("/author/screen_name")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut formats = Vec::new();
    let mut thumbnails = Vec::new();
    let mut duration = None;

    if let Some(videos) = tweet.pointer("/media/videos").and_then(Value::as_array) {
        for (idx, v) in videos.iter().enumerate() {
            if let Some(thumb) = v.get("thumbnail_url").and_then(Value::as_str) {
                thumbnails.push(Thumbnail {
                    url: thumb.to_owned(),
                    ..Default::default()
                });
            }
            if duration.is_none() {
                duration = v.get("duration").and_then(Value::as_f64);
            }
            if let Some(variants) = v.get("variants").and_then(Value::as_array) {
                for (vi, var) in variants.iter().enumerate() {
                    let Some(u) = var.get("url").and_then(Value::as_str) else {
                        continue;
                    };
                    let ct = var
                        .get("content_type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let is_hls = ct.contains("mpegURL");
                    formats.push(Format {
                        format_id: format!("fx-{idx}-{vi}"),
                        ext: "mp4".into(),
                        url: u.to_owned(),
                        protocol: if is_hls {
                            Protocol::Hls
                        } else {
                            Protocol::Http
                        },
                        tbr: var
                            .get("bitrate")
                            .and_then(Value::as_f64)
                            .map(|b| b / 1000.0),
                        vcodec: Some("h264".into()),
                        acodec: Some("aac".into()),
                        http_headers: headers.clone(),
                        ..Default::default()
                    });
                }
            } else if let Some(u) = v.get("url").and_then(Value::as_str) {
                formats.push(Format {
                    format_id: format!("fx-{idx}"),
                    ext: "mp4".into(),
                    url: u.to_owned(),
                    protocol: Protocol::Http,
                    width: v.get("width").and_then(Value::as_u64).map(|n| n as u32),
                    height: v.get("height").and_then(Value::as_u64).map(|n| n as u32),
                    vcodec: Some("h264".into()),
                    acodec: Some("aac".into()),
                    http_headers: headers.clone(),
                    ..Default::default()
                });
            }
        }
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "twitter",
            message: format!("no video found in tweet '{tweet_id}'"),
        });
    }

    let title = if text.is_empty() {
        format!("Tweet {tweet_id}")
    } else {
        text.lines().next().unwrap_or(text).to_owned()
    };

    Ok(MediaInfo {
        id: tweet_id.to_owned(),
        extractor: "twitter".into(),
        extractor_key: "Twitter".into(),
        title,
        description: (!text.is_empty()).then_some(text.to_owned()),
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_tweet_id_and_parses_gql_fixture() {
        let u = Url::parse("https://x.com/rustlang/status/1800000000000000000?s=20").unwrap();
        assert_eq!(extract_tweet_id(&u).as_deref(), Some("1800000000000000000"));

        let fixture = serde_json::json!({
            "data": {
                "tweetResult": {
                    "result": {
                        "core": {
                            "user_results": {
                                "result": {
                                    "legacy": { "name": "Rust Language", "screen_name": "rustlang" }
                                }
                            }
                        },
                        "legacy": {
                            "full_text": "Rust 2024 demo video",
                            "favorite_count": 321,
                            "extended_entities": {
                                "media": [{
                                    "media_url_https": "https://pbs.twimg.com/thumb.jpg",
                                    "video_info": {
                                        "duration_millis": 12500,
                                        "variants": [
                                            {
                                                "bitrate": 832_000,
                                                "content_type": "video/mp4",
                                                "url": "https://video.twimg.com/vid/720x720/clip.mp4"
                                            },
                                            {
                                                "content_type": "application/x-mpegURL",
                                                "url": "https://video.twimg.com/pl/clip.m3u8"
                                            }
                                        ]
                                    }
                                }]
                            }
                        }
                    }
                }
            }
        });

        let info = parse_twitter_gql_response(
            "1800000000000000000",
            u.as_str(),
            &fixture,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(info.title, "Rust 2024 demo video");
        assert_eq!(info.uploader_id.as_deref(), Some("rustlang"));
        assert_eq!(info.duration, Some(12.5));
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].tbr, Some(832.0));
        assert_eq!(info.formats[1].protocol, Protocol::Hls);
    }
}
