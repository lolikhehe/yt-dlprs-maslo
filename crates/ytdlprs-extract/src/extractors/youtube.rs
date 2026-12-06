use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::manifest::dash::parse_dash_mpd;
use ytdlprs_core::manifest::hls::{HlsPlaylist, parse_hls_playlist};
use ytdlprs_core::{Format, MediaInfo, Protocol, Subtitle, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const YOUTUBE_HOSTS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "youtube-nocookie.com",
    "youtubekids.com",
];

#[derive(Debug, Clone, Copy)]
struct InnerTubeClientSpec {
    key: &'static str,
    client_name: &'static str,
    client_version: &'static str,
    client_id: &'static str,
    user_agent: &'static str,
    device_make: Option<&'static str>,
    device_model: Option<&'static str>,
    os_name: Option<&'static str>,
    os_version: Option<&'static str>,
    android_sdk: Option<u32>,
}

const CLIENT_SPECS: &[InnerTubeClientSpec] = &[
    InnerTubeClientSpec {
        key: "android_vr",
        client_name: "ANDROID_VR",
        client_version: "1.65.10",
        client_id: "28",
        user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip",
        device_make: Some("Oculus"),
        device_model: Some("Quest 3"),
        os_name: Some("Android"),
        os_version: Some("12L"),
        android_sdk: Some(32),
    },
    InnerTubeClientSpec {
        key: "ios",
        client_name: "IOS",
        client_version: "21.26.4",
        client_id: "5",
        user_agent: "com.google.ios.youtube/21.26.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        device_make: Some("Apple"),
        device_model: Some("iPhone16,2"),
        os_name: Some("iPhone"),
        os_version: Some("18.3.2.22D82"),
        android_sdk: None,
    },
    InnerTubeClientSpec {
        key: "android",
        client_name: "ANDROID",
        client_version: "21.26.364",
        client_id: "3",
        user_agent: "com.google.android.youtube/21.26.364 (Linux; U; Android 11) gzip",
        device_make: None,
        device_model: None,
        os_name: Some("Android"),
        os_version: Some("11"),
        android_sdk: Some(30),
    },
    InnerTubeClientSpec {
        key: "tv",
        client_name: "TVHTML5",
        client_version: "7.20260707.07.00",
        client_id: "7",
        user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)",
        device_make: None,
        device_model: None,
        os_name: None,
        os_version: None,
        android_sdk: None,
    },
    InnerTubeClientSpec {
        key: "web",
        client_name: "WEB",
        client_version: "2.20260708.00.00",
        client_id: "1",
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        device_make: None,
        device_model: None,
        os_name: None,
        os_version: None,
        android_sdk: None,
    },
];

#[derive(Debug, Default)]
pub struct YouTubeExtractor;

impl YouTubeExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for YouTubeExtractor {
    fn name(&self) -> &'static str {
        "youtube"
    }

    fn hosts(&self) -> &'static [&'static str] {
        YOUTUBE_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        extract_video_id(url).is_some()
    }

    fn extract<'a>(
        &'a self,
        url: &'a Url,
        http: &'a HttpClient,
        options: &'a ExtractOptions,
        js_solver: &'a Arc<dyn JsChallengeSolver>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ExtractResult, ExtractError>> {
        Box::pin(async move {
            let video_id = extract_video_id(url).ok_or_else(|| ExtractError::ExtractionFailed {
                extractor: "youtube",
                message: format!("could not extract YouTube video ID from '{url}'"),
            })?;

            let client_order: Vec<&InnerTubeClientSpec> = if options.youtube_clients.is_empty() {
                CLIENT_SPECS.iter().collect()
            } else {
                options
                    .youtube_clients
                    .iter()
                    .filter_map(|req| {
                        CLIENT_SPECS
                            .iter()
                            .find(|c| c.key.eq_ignore_ascii_case(req))
                    })
                    .collect()
            };

            let mut best_info: Option<MediaInfo> = None;
            let mut last_reason: Option<String> = None;

            for spec in client_order {
                if cancel.is_cancelled() {
                    return Err(ExtractError::Cancelled);
                }

                match fetch_innertube_player(&video_id, spec, http, options, cancel).await {
                    Ok(resp) => {
                        match parse_player_response(
                            &video_id,
                            url.as_str(),
                            &resp,
                            Some(spec.user_agent),
                            js_solver,
                        ) {
                            Ok(mut info) => {
                                expand_manifests(&mut info, http, options, cancel).await;
                                if info
                                    .formats
                                    .iter()
                                    .any(|f| !f.needs_decipher && !f.url.is_empty())
                                {
                                    return Ok(ExtractResult::Video(Box::new(info)));
                                }
                                if best_info.is_none() {
                                    best_info = Some(info);
                                }
                            }
                            Err(ExtractError::Unavailable { reason, .. }) => {
                                tracing::debug!(client = spec.key, %reason, "InnerTube client unavailable");
                                last_reason = Some(reason);
                            }
                            Err(e) => {
                                tracing::debug!(client = spec.key, error = %e, "InnerTube parse failed");
                                last_reason = Some(e.to_string());
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!(client = spec.key, error = %e, "InnerTube request failed");
                        last_reason = Some(e.to_string());
                    }
                }
            }

            // Fallback: HTML watch page ytInitialPlayerResponse
            let watch_url = format!(
                "https://www.youtube.com/watch?v={video_id}&bpctr=9999999999&has_verified=1"
            );
            if let Ok(html) = http
                .get_text(&watch_url, &options.extra_headers, cancel)
                .await
                && let Some(player_json) = extract_initial_player_response(&html)
                && let Ok(mut info) =
                    parse_player_response(&video_id, url.as_str(), &player_json, None, js_solver)
            {
                expand_manifests(&mut info, http, options, cancel).await;
                if !info.formats.is_empty() {
                    return Ok(ExtractResult::Video(Box::new(info)));
                }
                if best_info.is_none() {
                    best_info = Some(info);
                }
            }

            if let Some(info) = best_info {
                return Ok(ExtractResult::Video(Box::new(info)));
            }

            Err(ExtractError::Unavailable {
                extractor: "youtube",
                reason: last_reason.unwrap_or_else(|| "all YouTube clients failed".to_owned()),
            })
        })
    }
}

async fn fetch_innertube_player(
    video_id: &str,
    spec: &InnerTubeClientSpec,
    http: &HttpClient,
    options: &ExtractOptions,
    cancel: &CancellationToken,
) -> Result<Value, ExtractError> {
    let endpoint = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";

    let mut client_obj = serde_json::Map::new();
    client_obj.insert("clientName".into(), json!(spec.client_name));
    client_obj.insert("clientVersion".into(), json!(spec.client_version));
    client_obj.insert("hl".into(), json!("en"));
    client_obj.insert("gl".into(), json!("US"));
    if let Some(make) = spec.device_make {
        client_obj.insert("deviceMake".into(), json!(make));
    }
    if let Some(model) = spec.device_model {
        client_obj.insert("deviceModel".into(), json!(model));
    }
    if let Some(os) = spec.os_name {
        client_obj.insert("osName".into(), json!(os));
    }
    if let Some(os_ver) = spec.os_version {
        client_obj.insert("osVersion".into(), json!(os_ver));
    }
    if let Some(sdk) = spec.android_sdk {
        client_obj.insert("androidSdkVersion".into(), json!(sdk));
    }

    let body = json!({
        "videoId": video_id,
        "context": {
            "client": Value::Object(client_obj),
        },
        "contentCheckOk": true,
        "racyCheckOk": true,
    });

    let mut headers = options.extra_headers.clone();
    headers.insert("User-Agent".into(), spec.user_agent.to_owned());
    headers.insert("X-YouTube-Client-Name".into(), spec.client_id.to_owned());
    headers.insert(
        "X-YouTube-Client-Version".into(),
        spec.client_version.to_owned(),
    );
    headers.insert("Origin".into(), "https://www.youtube.com".to_owned());

    Ok(http.post_json(endpoint, &body, &headers, cancel).await?)
}

async fn expand_manifests(
    info: &mut MediaInfo,
    http: &HttpClient,
    options: &ExtractOptions,
    cancel: &CancellationToken,
) {
    let hls_url = info.formats.iter().find_map(|f| {
        if f.protocol == Protocol::Hls {
            Some(f.url.clone())
        } else {
            None
        }
    });
    let dash_url = info.formats.iter().find_map(|f| {
        if f.protocol == Protocol::Dash {
            Some(f.url.clone())
        } else {
            None
        }
    });

    if !options.skip_hls_manifest
        && let Some(url) = hls_url
        && let Ok(text) = http.get_text(&url, &info.http_headers, cancel).await
        && let Ok(HlsPlaylist::Master(master)) = parse_hls_playlist(&text, &url)
    {
        for (idx, v) in master.variants.into_iter().enumerate() {
            let tbr = v.bandwidth.map(|b| b as f64 / 1000.0);
            info.formats.push(Format {
                format_id: format!("hls-{idx}"),
                format_note: v.name.clone(),
                ext: "mp4".into(),
                url: v.uri.clone(),
                protocol: Protocol::Hls,
                width: v.width,
                height: v.height,
                fps: v.fps,
                vcodec: v.codecs.clone(),
                acodec: None,
                tbr,
                manifest_url: Some(url.clone()),
                http_headers: info.http_headers.clone(),
                hls_variant: Some(v),
                ..Default::default()
            });
        }
    }

    if !options.skip_dash_manifest
        && let Some(url) = dash_url
        && let Ok(xml) = http.get_text(&url, &info.http_headers, cancel).await
        && let Ok(mpd) = parse_dash_mpd(&xml, &url)
    {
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
            info.formats.push(Format {
                format_id: format!("dash-{}", rep.id),
                ext: ext.into(),
                url: url.clone(),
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
                tbr: rep.bandwidth.map(|b| b as f64 / 1000.0),
                asr: rep.audio_sampling_rate,
                language: rep.language.clone(),
                manifest_url: Some(url.clone()),
                http_headers: info.http_headers.clone(),
                dash_representation: Some(rep),
                ..Default::default()
            });
        }
    }
}

pub fn parse_player_response(
    video_id: &str,
    original_url: &str,
    root: &Value,
    client_ua: Option<&str>,
    js_solver: &Arc<dyn JsChallengeSolver>,
) -> Result<MediaInfo, ExtractError> {
    if let Some(playability) = root.get("playabilityStatus") {
        let status = playability
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN");
        if status != "OK" {
            let reason = playability
                .get("reason")
                .and_then(Value::as_str)
                .or_else(|| {
                    playability
                        .pointer("/errorScreen/playerErrorMessageRenderer/reason/simpleText")
                        .and_then(Value::as_str)
                })
                .unwrap_or(status);
            return Err(ExtractError::Unavailable {
                extractor: "youtube",
                reason: format!("{status}: {reason}"),
            });
        }
    }

    let details = root.get("videoDetails").unwrap_or(&Value::Null);
    let title = details
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(video_id)
        .to_owned();
    let uploader = details
        .get("author")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let channel_id = details
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let duration = details.get("lengthSeconds").and_then(|v| {
        v.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| v.as_f64())
    });
    let view_count = details.get("viewCount").and_then(|v| {
        v.as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| v.as_u64())
    });
    let description = details
        .get("shortDescription")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let is_live = details
        .get("isLiveContent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && details
            .get("isLive")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let upload_date = root
        .pointer("/microformat/playerMicroformatRenderer/uploadDate")
        .and_then(Value::as_str)
        .map(|d| d.replace('-', "").chars().take(8).collect::<String>());

    let mut thumbnails = Vec::new();
    if let Some(arr) = details
        .pointer("/thumbnail/thumbnails")
        .and_then(Value::as_array)
    {
        for t in arr {
            if let Some(u) = t.get("url").and_then(Value::as_str) {
                thumbnails.push(Thumbnail {
                    id: None,
                    url: u.to_owned(),
                    width: t.get("width").and_then(Value::as_u64).map(|v| v as u32),
                    height: t.get("height").and_then(Value::as_u64).map(|v| v as u32),
                    preference: None,
                });
            }
        }
    }

    let mut http_headers = BTreeMap::new();
    if let Some(ua) = client_ua {
        http_headers.insert("User-Agent".into(), ua.to_owned());
    }

    let mut formats = Vec::new();
    if let Some(streaming) = root.get("streamingData") {
        for key in ["formats", "adaptiveFormats"] {
            if let Some(arr) = streaming.get(key).and_then(Value::as_array) {
                for item in arr {
                    if let Some(fmt) = parse_youtube_format(item, &http_headers, js_solver) {
                        formats.push(fmt);
                    }
                }
            }
        }
        if let Some(hls_url) = streaming.get("hlsManifestUrl").and_then(Value::as_str) {
            formats.push(Format {
                format_id: "hls-manifest".into(),
                format_note: Some("HLS master manifest".into()),
                ext: "mp4".into(),
                url: hls_url.to_owned(),
                protocol: Protocol::Hls,
                manifest_url: Some(hls_url.to_owned()),
                http_headers: http_headers.clone(),
                ..Default::default()
            });
        }
        if let Some(dash_url) = streaming.get("dashManifestUrl").and_then(Value::as_str) {
            formats.push(Format {
                format_id: "dash-manifest".into(),
                format_note: Some("DASH MPD manifest".into()),
                ext: "mp4".into(),
                url: dash_url.to_owned(),
                protocol: Protocol::Dash,
                manifest_url: Some(dash_url.to_owned()),
                http_headers: http_headers.clone(),
                ..Default::default()
            });
        }
    }

    let mut subtitles: BTreeMap<String, Vec<Subtitle>> = BTreeMap::new();
    if let Some(tracks) = root
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    {
        for track in tracks {
            let Some(lang) = track.get("languageCode").and_then(Value::as_str) else {
                continue;
            };
            let Some(base_url) = track.get("baseUrl").and_then(Value::as_str) else {
                continue;
            };
            let is_auto = track
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| k == "asr");
            let name = track
                .pointer("/name/simpleText")
                .and_then(Value::as_str)
                .map(str::to_owned);
            subtitles
                .entry(lang.to_owned())
                .or_default()
                .push(Subtitle {
                    lang: lang.to_owned(),
                    name,
                    ext: "vtt".into(),
                    url: format!("{base_url}&fmt=vtt"),
                    is_auto,
                });
        }
    }

    Ok(MediaInfo {
        id: video_id.to_owned(),
        extractor: "youtube".into(),
        extractor_key: "Youtube".into(),
        title,
        description,
        uploader: uploader.clone(),
        uploader_id: channel_id.clone(),
        channel: uploader,
        channel_id,
        duration,
        upload_date,
        view_count,
        like_count: None,
        webpage_url: format!("https://www.youtube.com/watch?v={video_id}"),
        original_url: original_url.to_owned(),
        is_live,
        ext: "mp4".into(),
        formats,
        thumbnails,
        subtitles,
        chapters: Vec::new(),
        http_headers,
    })
}

fn parse_youtube_format(
    item: &Value,
    http_headers: &BTreeMap<String, String>,
    js_solver: &Arc<dyn JsChallengeSolver>,
) -> Option<Format> {
    let itag = item.get("itag").and_then(Value::as_u64)?;
    let mime_raw = item.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let (ext, vcodec, acodec) = parse_mime_type(mime_raw);

    let (url, needs_decipher) = if let Some(u) = item.get("url").and_then(Value::as_str) {
        (u.to_owned(), false)
    } else {
        let cipher = item
            .get("signatureCipher")
            .or_else(|| item.get("cipher"))
            .and_then(Value::as_str)?;
        parse_signature_cipher(cipher, js_solver)?
    };

    let width = item.get("width").and_then(Value::as_u64).map(|v| v as u32);
    let height = item.get("height").and_then(Value::as_u64).map(|v| v as u32);
    let fps = item.get("fps").and_then(Value::as_f64);
    let bitrate = item
        .get("bitrate")
        .and_then(Value::as_f64)
        .map(|b| b / 1000.0);
    let average_bitrate = item
        .get("averageBitrate")
        .and_then(Value::as_f64)
        .map(|b| b / 1000.0);
    let filesize = item
        .get("contentLength")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok());
    let asr = item
        .get("audioSampleRate")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u32>().ok());
    let quality_label = item
        .get("qualityLabel")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let language = item
        .pointer("/audioTrack/id")
        .and_then(Value::as_str)
        .and_then(|id| id.split('.').next())
        .map(str::to_owned);

    let tbr = average_bitrate.or(bitrate);
    let has_v = vcodec.as_deref().is_some_and(|v| v != "none") || width.is_some();
    let has_a = acodec.as_deref().is_some_and(|a| a != "none") || asr.is_some();

    Some(Format {
        format_id: itag.to_string(),
        format_note: quality_label,
        ext,
        url,
        protocol: Protocol::Http,
        width,
        height,
        fps,
        vcodec,
        acodec,
        tbr,
        vbr: if has_v && !has_a { tbr } else { None },
        abr: if !has_v && has_a { tbr } else { None },
        asr,
        filesize,
        language,
        http_headers: http_headers.clone(),
        needs_decipher,
        ..Default::default()
    })
}

fn parse_signature_cipher(
    cipher: &str,
    js_solver: &Arc<dyn JsChallengeSolver>,
) -> Option<(String, bool)> {
    let mut base_url: Option<String> = None;
    let mut sp = "signature".to_owned();
    let mut sig: Option<String> = None;

    for (k, v) in url::form_urlencoded::parse(cipher.as_bytes()) {
        match k.as_ref() {
            "url" => base_url = Some(v.into_owned()),
            "sp" => sp = v.into_owned(),
            "s" => sig = Some(v.into_owned()),
            _ => {}
        }
    }

    let base = base_url?;
    if let Some(raw_sig) = sig {
        if let Some(deciphered) = js_solver.decipher_signature("", &raw_sig) {
            let sep = if base.contains('?') { '&' } else { '?' };
            return Some((format!("{base}{sep}{sp}={deciphered}"), false));
        }
        return Some((base, true));
    }
    Some((base, false))
}

fn parse_mime_type(mime: &str) -> (String, Option<String>, Option<String>) {
    let (essence, rest) = mime.split_once(';').unwrap_or((mime, ""));
    let essence = essence.trim().to_ascii_lowercase();
    let is_audio = essence.starts_with("audio/");

    let ext = if essence.contains("mp4") {
        if is_audio { "m4a" } else { "mp4" }
    } else if essence.contains("webm") {
        "webm"
    } else if essence.contains("3gpp") {
        "3gp"
    } else {
        "mp4"
    }
    .to_owned();

    let mut codecs_str: Option<&str> = None;
    if let Some(idx) = rest.find("codecs=") {
        let after = &rest[idx + 7..];
        codecs_str = Some(after.trim().trim_matches('"'));
    }

    let (vcodec, acodec) = match codecs_str {
        Some(c) => {
            let parts: Vec<&str> = c
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if is_audio {
                (Some("none".into()), parts.first().map(|s| (*s).to_owned()))
            } else if parts.len() >= 2 {
                (Some(parts[0].to_owned()), Some(parts[1].to_owned()))
            } else if parts.len() == 1 {
                (Some(parts[0].to_owned()), Some("none".into()))
            } else {
                (None, None)
            }
        }
        None => (None, None),
    };

    (ext, vcodec, acodec)
}

#[must_use]
pub fn extract_video_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let stripped = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("m."))
        .unwrap_or(&host);

    if stripped == "youtu.be" {
        let seg = url.path_segments()?.next()?;
        return validate_video_id(seg);
    }

    if stripped == "youtube.com"
        || stripped.ends_with(".youtube.com")
        || stripped == "youtube-nocookie.com"
        || stripped == "youtubekids.com"
    {
        if let Some((_, v)) = url.query_pairs().find(|(k, _)| k == "v") {
            return validate_video_id(&v);
        }

        let segments: Vec<&str> = url.path_segments()?.collect();
        if segments.len() >= 2 && matches!(segments[0], "shorts" | "embed" | "live" | "v" | "e") {
            return validate_video_id(segments[1]);
        }
    }

    None
}

fn validate_video_id(candidate: &str) -> Option<String> {
    static ID_RE: OnceLock<Regex> = OnceLock::new();
    let re = ID_RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_-]{11}$").expect("valid regex"));
    let clean = candidate.trim();
    if re.is_match(clean) {
        Some(clean.to_owned())
    } else {
        None
    }
}

#[must_use]
pub fn extract_initial_player_response(html: &str) -> Option<Value> {
    let markers = [
        "var ytInitialPlayerResponse = ",
        "window[\"ytInitialPlayerResponse\"] = ",
        "ytInitialPlayerResponse = ",
    ];
    for marker in markers {
        if let Some(idx) = html.find(marker) {
            let start = idx + marker.len();
            if let Some(json_slice) = slice_balanced_json(&html[start..])
                && let Ok(val) = serde_json::from_str::<Value>(json_slice)
            {
                return Some(val);
            }
        }
    }
    None
}

fn slice_balanced_json(s: &str) -> Option<&str> {
    let trimmed_offset = s.len() - s.trim_start().len();
    let sub = &s[trimmed_offset..];
    if !sub.starts_with('{') {
        return None;
    }

    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;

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
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&sub[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::NoopJsSolver;

    #[test]
    fn extracts_video_ids_from_all_youtube_url_forms() {
        let cases = [
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
                Some("dQw4w9WgXcQ"),
            ),
            ("https://youtu.be/dQw4w9WgXcQ?si=xyz", Some("dQw4w9WgXcQ")),
            (
                "https://www.youtube.com/shorts/abcdefghijk",
                Some("abcdefghijk"),
            ),
            (
                "https://www.youtube.com/embed/12345678901",
                Some("12345678901"),
            ),
            (
                "https://www.youtube.com/live/AbCdEfGhIjK",
                Some("AbCdEfGhIjK"),
            ),
            (
                "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
                Some("dQw4w9WgXcQ"),
            ),
            ("https://www.youtube.com/watch?v=short", None),
        ];
        for (raw, expected) in cases {
            let url = Url::parse(raw).unwrap();
            assert_eq!(extract_video_id(&url).as_deref(), expected, "url: {raw}");
        }
    }

    #[test]
    fn parses_innertube_player_response_fixture() {
        let fixture = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "dQw4w9WgXcQ",
                "title": "Test Video Title",
                "author": "Test Channel",
                "channelId": "UC123",
                "lengthSeconds": "213",
                "viewCount": "1000000",
                "shortDescription": "Hello world",
                "thumbnail": {
                    "thumbnails": [
                        { "url": "https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg", "width": 1280, "height": 720 }
                    ]
                }
            },
            "streamingData": {
                "formats": [
                    {
                        "itag": 18,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=18",
                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                        "width": 640,
                        "height": 360,
                        "fps": 30,
                        "bitrate": 500_000,
                        "contentLength": "12345678"
                    }
                ],
                "adaptiveFormats": [
                    {
                        "itag": 251,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=251",
                        "mimeType": "audio/webm; codecs=\"opus\"",
                        "averageBitrate": 160_000,
                        "audioSampleRate": "48000",
                        "contentLength": "3000000"
                    }
                ]
            }
        });

        let solver: Arc<dyn JsChallengeSolver> = Arc::new(NoopJsSolver);
        let info = parse_player_response(
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &fixture,
            Some("TestUA"),
            &solver,
        )
        .unwrap();

        assert_eq!(info.title, "Test Video Title");
        assert_eq!(info.duration, Some(213.0));
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].format_id, "18");
        assert!(info.formats[0].is_muxed());
        assert_eq!(info.formats[1].format_id, "251");
        assert!(info.formats[1].is_audio_only());
        assert_eq!(info.formats[1].ext, "webm");
    }

    #[test]
    fn extracts_brace_balanced_player_response_from_html() {
        let html = r#"<html><script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"dQw4w9WgXcQ","title":"Brace {Test}"}};</script></html>"#;
        let val = extract_initial_player_response(html).unwrap();
        assert_eq!(val["videoDetails"]["title"], "Brace {Test}");
    }
}
