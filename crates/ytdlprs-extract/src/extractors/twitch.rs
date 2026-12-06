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

fn encode_query_component(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

const TWITCH_HOSTS: &[&str] = &["twitch.tv", "clips.twitch.tv", "go.twitch.tv"];
pub const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TWITCH_GQL_ENDPOINT: &str = "https://gql.twitch.tv/gql";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwitchTarget {
    Clip(String),
    Vod(String),
    Live(String),
}

#[derive(Debug, Default)]
pub struct TwitchExtractor;

impl TwitchExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for TwitchExtractor {
    fn name(&self) -> &'static str {
        "twitch"
    }

    fn hosts(&self) -> &'static [&'static str] {
        TWITCH_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        parse_twitch_target(url).is_some()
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
            let target =
                parse_twitch_target(url).ok_or_else(|| ExtractError::ExtractionFailed {
                    extractor: "twitch",
                    message: format!("unsupported Twitch URL '{url}'"),
                })?;

            let mut headers = options.extra_headers.clone();
            headers.insert("Client-Id".into(), TWITCH_CLIENT_ID.to_owned());

            match target {
                TwitchTarget::Clip(slug) => {
                    let body = json!({
                        "query": "query($slug: ID!) { clip(slug: $slug) { id slug title durationSeconds thumbnailURL viewCount broadcaster { displayName login } videoQualities { frameRate quality sourceURL } playbackAccessToken(params: { platform: \"web\", playerType: \"site\" }) { signature value } } }",
                        "variables": { "slug": slug }
                    });
                    let resp: Value = http
                        .post_json(TWITCH_GQL_ENDPOINT, &body, &headers, cancel)
                        .await?;
                    let info = parse_clip_gql_response(&slug, url.as_str(), &resp, &headers)?;
                    Ok(ExtractResult::Video(Box::new(info)))
                }
                TwitchTarget::Vod(vod_id) => {
                    let body = json!({
                        "query": "query($id: ID!) { video(id: $id) { id title lengthSeconds previewThumbnailURL viewCount owner { displayName login } } videoPlaybackAccessToken(id: $id, params: { platform: \"web\", playerType: \"site\" }) { signature value } }",
                        "variables": { "id": vod_id }
                    });
                    let resp: Value = http
                        .post_json(TWITCH_GQL_ENDPOINT, &body, &headers, cancel)
                        .await?;
                    let (mut info, usher_url) =
                        parse_vod_gql_response(&vod_id, url.as_str(), &resp, &headers)?;
                    populate_usher_formats(&mut info, &usher_url, options, &headers, http, cancel)
                        .await;
                    Ok(ExtractResult::Video(Box::new(info)))
                }
                TwitchTarget::Live(channel) => {
                    let body = json!({
                        "query": "query($login: String!) { user(login: $login) { id login displayName stream { id title viewersCount previewImageURL } } streamPlaybackAccessToken(channelName: $login, params: { platform: \"web\", playerType: \"site\" }) { signature value } }",
                        "variables": { "login": channel }
                    });
                    let resp: Value = http
                        .post_json(TWITCH_GQL_ENDPOINT, &body, &headers, cancel)
                        .await?;
                    let (mut info, usher_url) =
                        parse_live_gql_response(&channel, url.as_str(), &resp, &headers)?;
                    populate_usher_formats(&mut info, &usher_url, options, &headers, http, cancel)
                        .await;
                    Ok(ExtractResult::Video(Box::new(info)))
                }
            }
        })
    }
}

async fn populate_usher_formats(
    info: &mut MediaInfo,
    usher_url: &str,
    options: &ExtractOptions,
    headers: &BTreeMap<String, String>,
    http: &HttpClient,
    cancel: &CancellationToken,
) {
    if !options.skip_hls_manifest {
        let expanded =
            expand_hls_formats(usher_url, "hls", "mp4", false, headers, http, cancel).await;
        if !expanded.is_empty() {
            info.formats.extend(expanded);
            return;
        }
    }
    info.formats.push(Format {
        format_id: "hls-master".into(),
        ext: "mp4".into(),
        url: usher_url.to_owned(),
        protocol: Protocol::Hls,
        manifest_url: Some(usher_url.to_owned()),
        http_headers: headers.clone(),
        ..Default::default()
    });
}

#[must_use]
pub fn parse_twitch_target(url: &Url) -> Option<TwitchTarget> {
    let host = url.host_str()?.to_ascii_lowercase();
    let stripped = host.strip_prefix("www.").unwrap_or(&host);
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();

    if stripped == "clips.twitch.tv" {
        if segments.first() == Some(&"embed") {
            let slug = url
                .query_pairs()
                .find(|(k, _)| k == "clip")
                .map(|(_, v)| v.into_owned())?;
            return Some(TwitchTarget::Clip(slug));
        }
        return segments
            .first()
            .map(|s| TwitchTarget::Clip((*s).to_owned()));
    }

    if stripped != "twitch.tv" && stripped != "go.twitch.tv" {
        return None;
    }

    if segments.len() >= 3 && segments[1] == "clip" {
        return Some(TwitchTarget::Clip(segments[2].to_owned()));
    }
    if segments.len() >= 2 && segments[0] == "videos" {
        let id = segments[1].trim_start_matches('v');
        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
            return Some(TwitchTarget::Vod(id.to_owned()));
        }
        return None;
    }
    if let Some(&first) = segments.first() {
        let reserved = [
            "videos",
            "directory",
            "settings",
            "subscriptions",
            "inventory",
            "wallet",
            "drops",
            "turbo",
            "search",
            "downloads",
        ];
        if !reserved.contains(&first) {
            return Some(TwitchTarget::Live(first.to_ascii_lowercase()));
        }
    }
    None
}

pub fn parse_clip_gql_response(
    slug: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    let clip = root
        .pointer("/data/clip")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ExtractError::Unavailable {
            extractor: "twitch",
            reason: format!("Twitch clip '{slug}' not found"),
        })?;

    let title = clip
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(slug)
        .to_owned();
    let duration = clip.get("durationSeconds").and_then(Value::as_f64);
    let view_count = clip.get("viewCount").and_then(Value::as_u64);
    let uploader = clip
        .pointer("/broadcaster/displayName")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = clip
        .pointer("/broadcaster/login")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut thumbnails = Vec::new();
    if let Some(thumb) = clip.get("thumbnailURL").and_then(Value::as_str) {
        thumbnails.push(Thumbnail {
            url: thumb.to_owned(),
            ..Default::default()
        });
    }

    let sig = clip
        .pointer("/playbackAccessToken/signature")
        .and_then(Value::as_str);
    let token = clip
        .pointer("/playbackAccessToken/value")
        .and_then(Value::as_str);

    let mut formats = Vec::new();
    if let Some(qualities) = clip.get("videoQualities").and_then(Value::as_array) {
        for q in qualities {
            let Some(src) = q.get("sourceURL").and_then(Value::as_str) else {
                continue;
            };
            let quality_label = q.get("quality").and_then(Value::as_str).unwrap_or("source");
            let fps = q.get("frameRate").and_then(Value::as_f64);
            let height = quality_label.parse::<u32>().ok();

            let signed_url = if let (Some(s), Some(t)) = (sig, token)
                && !src.contains("sig=")
            {
                let sep = if src.contains('?') { '&' } else { '?' };
                let enc_s = encode_query_component(s);
                let enc_t = encode_query_component(t);
                format!("{src}{sep}sig={enc_s}&token={enc_t}")
            } else {
                src.to_owned()
            };

            formats.push(Format {
                format_id: format!("{quality_label}p"),
                format_note: Some(format!("{quality_label}p")),
                ext: "mp4".into(),
                url: signed_url,
                protocol: Protocol::Http,
                height,
                fps,
                vcodec: Some("avc1".into()),
                acodec: Some("mp4a".into()),
                http_headers: headers.clone(),
                ..Default::default()
            });
        }
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "twitch",
            message: format!("no video qualities returned for Twitch clip '{slug}'"),
        });
    }

    Ok(MediaInfo {
        id: slug.to_owned(),
        extractor: "twitch".into(),
        extractor_key: "TwitchClips".into(),
        title,
        uploader,
        uploader_id,
        duration,
        view_count,
        webpage_url: original_url.to_owned(),
        original_url: original_url.to_owned(),
        ext: "mp4".into(),
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    })
}

pub fn parse_vod_gql_response(
    vod_id: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<(MediaInfo, String), ExtractError> {
    let video = root
        .pointer("/data/video")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ExtractError::Unavailable {
            extractor: "twitch",
            reason: format!("Twitch VOD '{vod_id}' not found"),
        })?;
    let tok = root
        .pointer("/data/videoPlaybackAccessToken")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "twitch",
            message: format!("missing playback access token for Twitch VOD '{vod_id}'"),
        })?;

    let sig = tok
        .get("signature")
        .and_then(Value::as_str)
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "twitch",
            message: "missing VOD signature".into(),
        })?;
    let val =
        tok.get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| ExtractError::ExtractionFailed {
                extractor: "twitch",
                message: "missing VOD token value".into(),
            })?;

    let usher_url = format!(
        "https://usher.ttvnw.net/vod/{vod_id}.m3u8?nauth={}&nauthsig={}&allow_source=true&allow_audio_only=true&player_backend=mediaplayer",
        encode_query_component(val),
        encode_query_component(sig)
    );

    let title = video
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(vod_id)
        .to_owned();
    let duration = video.get("lengthSeconds").and_then(Value::as_f64);
    let view_count = video.get("viewCount").and_then(Value::as_u64);
    let uploader = video
        .pointer("/owner/displayName")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = video
        .pointer("/owner/login")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut thumbnails = Vec::new();
    if let Some(thumb) = video.get("previewThumbnailURL").and_then(Value::as_str) {
        thumbnails.push(Thumbnail {
            url: thumb.to_owned(),
            ..Default::default()
        });
    }

    let info = MediaInfo {
        id: format!("v{vod_id}"),
        extractor: "twitch".into(),
        extractor_key: "TwitchVod".into(),
        title,
        uploader,
        uploader_id,
        duration,
        view_count,
        webpage_url: original_url.to_owned(),
        original_url: original_url.to_owned(),
        ext: "mp4".into(),
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    };
    Ok((info, usher_url))
}

pub fn parse_live_gql_response(
    channel: &str,
    original_url: &str,
    root: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<(MediaInfo, String), ExtractError> {
    let user = root
        .pointer("/data/user")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ExtractError::Unavailable {
            extractor: "twitch",
            reason: format!("Twitch channel '{channel}' not found"),
        })?;
    let stream =
        user.get("stream")
            .filter(|v| !v.is_null())
            .ok_or_else(|| ExtractError::Unavailable {
                extractor: "twitch",
                reason: format!("Twitch channel '{channel}' is currently offline"),
            })?;
    let tok = root
        .pointer("/data/streamPlaybackAccessToken")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "twitch",
            message: format!("missing playback access token for '{channel}'"),
        })?;

    let sig = tok
        .get("signature")
        .and_then(Value::as_str)
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "twitch",
            message: "missing stream signature".into(),
        })?;
    let val =
        tok.get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| ExtractError::ExtractionFailed {
                extractor: "twitch",
                message: "missing stream token value".into(),
            })?;

    let usher_url = format!(
        "https://usher.ttvnw.net/api/channel/hls/{channel}.m3u8?sig={}&token={}&allow_source=true&allow_audio_only=true",
        encode_query_component(sig),
        encode_query_component(val)
    );

    let title = stream
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(channel)
        .to_owned();
    let uploader = user
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let view_count = stream.get("viewersCount").and_then(Value::as_u64);

    let mut thumbnails = Vec::new();
    if let Some(thumb) = stream.get("previewImageURL").and_then(Value::as_str) {
        thumbnails.push(Thumbnail {
            url: thumb.to_owned(),
            ..Default::default()
        });
    }

    let info = MediaInfo {
        id: channel.to_owned(),
        extractor: "twitch".into(),
        extractor_key: "TwitchStream".into(),
        title,
        uploader,
        uploader_id: Some(channel.to_owned()),
        view_count,
        webpage_url: original_url.to_owned(),
        original_url: original_url.to_owned(),
        is_live: true,
        ext: "mp4".into(),
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    };
    Ok((info, usher_url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_twitch_url_targets() {
        assert_eq!(
            parse_twitch_target(&Url::parse("https://clips.twitch.tv/FunClipSlug").unwrap()),
            Some(TwitchTarget::Clip("FunClipSlug".into()))
        );
        assert_eq!(
            parse_twitch_target(
                &Url::parse("https://www.twitch.tv/streamer/clip/AnotherSlug").unwrap()
            ),
            Some(TwitchTarget::Clip("AnotherSlug".into()))
        );
        assert_eq!(
            parse_twitch_target(&Url::parse("https://www.twitch.tv/videos/2147483647").unwrap()),
            Some(TwitchTarget::Vod("2147483647".into()))
        );
        assert_eq!(
            parse_twitch_target(&Url::parse("https://www.twitch.tv/SomeStreamer").unwrap()),
            Some(TwitchTarget::Live("somestreamer".into()))
        );
    }

    #[test]
    fn parses_clip_and_vod_gql_fixtures() {
        let clip_fixture = serde_json::json!({
            "data": {
                "clip": {
                    "id": "123",
                    "slug": "AwesomeClip",
                    "title": "Epic Play",
                    "durationSeconds": 30,
                    "viewCount": 4200,
                    "thumbnailURL": "https://clips-media-assets2.twitch.tv/thumb.jpg",
                    "broadcaster": { "displayName": "ProPlayer", "login": "proplayer" },
                    "videoQualities": [
                        {
                            "frameRate": 60.0,
                            "quality": "1080",
                            "sourceURL": "https://production.assets.clips.twitchcdn.net/1080.mp4"
                        },
                        {
                            "frameRate": 30.0,
                            "quality": "720",
                            "sourceURL": "https://production.assets.clips.twitchcdn.net/720.mp4"
                        }
                    ],
                    "playbackAccessToken": {
                        "signature": "abcdef",
                        "value": "{\"clip_uri\":\"...\"}"
                    }
                }
            }
        });

        let info = parse_clip_gql_response(
            "AwesomeClip",
            "https://clips.twitch.tv/AwesomeClip",
            &clip_fixture,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(info.title, "Epic Play");
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].height, Some(1080));
        assert!(info.formats[0].url.contains("sig=abcdef"));

        let vod_fixture = serde_json::json!({
            "data": {
                "video": {
                    "id": "999888",
                    "title": "Speedrun Stream",
                    "lengthSeconds": 3600,
                    "viewCount": 500,
                    "owner": { "displayName": "Runner", "login": "runner" }
                },
                "videoPlaybackAccessToken": {
                    "signature": "sig123",
                    "value": "tok_val"
                }
            }
        });
        let (vod_info, usher) = parse_vod_gql_response(
            "999888",
            "https://www.twitch.tv/videos/999888",
            &vod_fixture,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(vod_info.title, "Speedrun Stream");
        assert_eq!(vod_info.duration, Some(3600.0));
        assert!(usher.starts_with("https://usher.ttvnw.net/vod/999888.m3u8?"));
        assert!(usher.contains("nauthsig=sig123"));
    }
}
