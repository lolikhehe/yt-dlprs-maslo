use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::manifest::dash::parse_dash_mpd;
use ytdlprs_core::manifest::hls::{HlsPlaylist, parse_hls_playlist};
use ytdlprs_core::{Format, MediaInfo, PlaylistEntry, PlaylistInfo, Protocol, Subtitle, Thumbnail};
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
        key: "visionos",
        client_name: "VISIONOS",
        client_version: "1.02",
        client_id: "101",
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        device_make: Some("Apple"),
        device_model: Some("RealityDevice17,1"),
        os_name: Some("visionOS"),
        os_version: Some("26.5.23O471"),
        android_sdk: None,
    },
    InnerTubeClientSpec {
        key: "ios_producer",
        client_name: "IOS_PRODUCER",
        client_version: "0.147.945",
        client_id: "92",
        user_agent: "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        device_make: Some("Apple"),
        device_model: Some("iPhone16,2"),
        os_name: Some("iPhone"),
        os_version: Some("18.3.2.22D82"),
        android_sdk: None,
    },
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
        client_version: "20.10.4",
        client_id: "5",
        user_agent: "com.google.ios.youtube/20.10.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        device_make: Some("Apple"),
        device_model: Some("iPhone16,2"),
        os_name: Some("iPhone"),
        os_version: Some("18.3.2.22D82"),
        android_sdk: None,
    },
    InnerTubeClientSpec {
        key: "android",
        client_name: "ANDROID",
        client_version: "20.10.38",
        client_id: "3",
        user_agent: "com.google.android.youtube/20.10.38 (Linux; U; Android 11) gzip",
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

pub const DEFAULT_FALLBACK_CLIENT_KEYS: &[&str] = &[
    "visionos",
    "ios_producer",
    "android_vr",
    "ios",
    "android",
    "tv",
    "web",
];

#[must_use]
pub fn client_user_agent_for_key(key: &str) -> Option<&'static str> {
    CLIENT_SPECS
        .iter()
        .find(|spec| spec.key.eq_ignore_ascii_case(key))
        .map(|spec| spec.user_agent)
}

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
        extract_video_id(url).is_some() || extract_playlist_id(url).is_some()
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
            let playlist_id = extract_playlist_id(url);
            let video_id_opt = extract_video_id(url);

            // Handle playlist URLs (or watch+list when --no-playlist is off and list is not a mix)
            if let Some(list_id) = playlist_id.as_deref() {
                let is_explicit_playlist = url.path() == "/playlist" || video_id_opt.is_none();
                let is_watch_playlist =
                    video_id_opt.is_some() && !options.no_playlist && !list_id.starts_with("RD");
                if is_explicit_playlist || is_watch_playlist {
                    match extract_playlist(list_id, url.as_str(), http, options, cancel).await {
                        Ok(pl) if !pl.entries.is_empty() => {
                            return Ok(ExtractResult::Playlist(Box::new(pl)));
                        }
                        Ok(pl) => {
                            if video_id_opt.is_none() {
                                return Ok(ExtractResult::Playlist(Box::new(pl)));
                            }
                        }
                        Err(_) if video_id_opt.is_some() => {}
                        Err(e) => return Err(e),
                    }
                }
            }

            let video_id = video_id_opt.ok_or_else(|| ExtractError::ExtractionFailed {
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
            let mut cached_watch_html: Option<String> = None;

            let visitor_data = fetch_or_cached_visitor_data(http, options, cancel).await;

            for spec in client_order {
                if cancel.is_cancelled() {
                    return Err(ExtractError::Cancelled);
                }

                match fetch_innertube_player(
                    &video_id,
                    spec,
                    visitor_data.as_deref(),
                    http,
                    options,
                    cancel,
                )
                .await
                {
                    Ok(resp) => {
                        match parse_player_response(
                            &video_id,
                            url.as_str(),
                            &resp,
                            Some(spec.user_agent),
                        ) {
                            Ok((mut info, ciphers)) => {
                                let solve_n_param = matches!(spec.key, "web" | "tv");
                                resolve_js_challenges(
                                    &mut info,
                                    &ciphers,
                                    None,
                                    solve_n_param,
                                    &mut cached_watch_html,
                                    http,
                                    options,
                                    js_solver,
                                    cancel,
                                )
                                .await;
                                expand_manifests(&mut info, http, options, cancel).await;
                                let has_usable = info
                                    .formats
                                    .iter()
                                    .any(|f| !f.needs_decipher && !f.url.is_empty());
                                let has_adaptive = info.formats.iter().any(|f| {
                                    !f.needs_decipher
                                        && !f.url.is_empty()
                                        && (f.is_audio_only() || f.is_video_only())
                                });
                                if has_adaptive {
                                    return Ok(ExtractResult::Video(Box::new(info)));
                                }
                                if has_usable && best_info.is_none() {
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
            if cached_watch_html.is_none() {
                let watch_url = format!(
                    "https://www.youtube.com/watch?v={video_id}&bpctr=9999999999&has_verified=1"
                );
                if let Ok(html) = http
                    .get_text(&watch_url, &options.extra_headers, cancel)
                    .await
                {
                    cached_watch_html = Some(html);
                }
            }
            let html_player = cached_watch_html.as_deref().and_then(|html| {
                extract_initial_player_response(html)
                    .map(|player_json| (player_json, extract_player_js_url(html)))
            });
            if let Some((player_json, player_js)) = html_player
                && let Ok((mut info, ciphers)) =
                    parse_player_response(&video_id, url.as_str(), &player_json, None)
            {
                resolve_js_challenges(
                    &mut info,
                    &ciphers,
                    player_js.as_deref(),
                    true,
                    &mut cached_watch_html,
                    http,
                    options,
                    js_solver,
                    cancel,
                )
                .await;
                expand_manifests(&mut info, http, options, cancel).await;
                if info
                    .formats
                    .iter()
                    .any(|f| !f.needs_decipher && !f.url.is_empty())
                {
                    return Ok(ExtractResult::Video(Box::new(info)));
                }
                if best_info.is_none() && info.formats.iter().any(|f| !f.url.is_empty()) {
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

const VISITOR_DATA_TTL: Duration = Duration::from_mins(30);

fn visitor_data_cache() -> &'static tokio::sync::RwLock<Option<(Instant, String)>> {
    static CACHE: OnceLock<tokio::sync::RwLock<Option<(Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::RwLock::new(None))
}

async fn fetch_or_cached_visitor_data(
    http: &HttpClient,
    options: &ExtractOptions,
    cancel: &CancellationToken,
) -> Option<String> {
    if let Some(explicit) = options
        .youtube_visitor_data
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(explicit.to_owned());
    }
    {
        let guard = visitor_data_cache().read().await;
        if let Some((ts, vd)) = guard.as_ref()
            && ts.elapsed() < VISITOR_DATA_TTL
        {
            return Some(vd.clone());
        }
    }

    let mut resolved = None;
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20260708.00.00"
            }
        }
    });
    if let Ok(resp) = http
        .post_json::<_, Value>(
            "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false",
            &body,
            &options.extra_headers,
            cancel,
        )
        .await
    {
        resolved = resp
            .pointer("/responseContext/visitorData")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }

    if resolved.is_none()
        && let Ok(text) = http
            .get_text(
                "https://www.youtube.com/sw.js_data",
                &options.extra_headers,
                cancel,
            )
            .await
    {
        static SW_VISITOR_RE: OnceLock<Regex> = OnceLock::new();
        let re = SW_VISITOR_RE.get_or_init(|| {
            Regex::new(r#""(Cg[A-Za-z0-9_%-]{15,})""#).expect("valid visitorData regex")
        });
        resolved = re
            .captures(&text)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_owned());
    }

    if let Some(ref vd) = resolved {
        let mut guard = visitor_data_cache().write().await;
        *guard = Some((Instant::now(), vd.clone()));
    }
    resolved
}

#[must_use]
pub fn resolve_po_token_for_client<'a>(
    spec_raw: Option<&'a str>,
    client_key: &str,
) -> Option<&'a str> {
    let raw = spec_raw?.trim();
    if raw.is_empty() {
        return None;
    }
    for part in raw.split([',', ';']) {
        let entry = part.trim();
        if entry.is_empty() {
            continue;
        }
        if let Some((target, token)) = entry.split_once('+') {
            let target_base = target.trim().split('.').next().unwrap_or("").trim();
            let token = token.trim();
            if !token.is_empty()
                && (target_base.eq_ignore_ascii_case(client_key)
                    || target_base.eq_ignore_ascii_case("all"))
            {
                return Some(token);
            }
        } else {
            return Some(entry);
        }
    }
    None
}

async fn fetch_innertube_player(
    video_id: &str,
    spec: &InnerTubeClientSpec,
    visitor_data: Option<&str>,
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
    if let Some(vd) = visitor_data {
        client_obj.insert("visitorData".into(), json!(vd));
    }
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

    let mut body = serde_json::Map::new();
    body.insert("videoId".into(), json!(video_id));
    body.insert(
        "context".into(),
        json!({
            "client": Value::Object(client_obj),
        }),
    );
    body.insert("contentCheckOk".into(), json!(true));
    body.insert("racyCheckOk".into(), json!(true));
    if let Some(po_token) =
        resolve_po_token_for_client(options.youtube_po_token.as_deref(), spec.key)
    {
        body.insert(
            "serviceIntegrityDimensions".into(),
            json!({ "poToken": po_token }),
        );
    }
    let body = Value::Object(body);

    let mut headers = options.extra_headers.clone();
    headers.insert("User-Agent".into(), spec.user_agent.to_owned());
    headers.insert("X-YouTube-Client-Name".into(), spec.client_id.to_owned());
    headers.insert(
        "X-YouTube-Client-Version".into(),
        spec.client_version.to_owned(),
    );
    headers.insert("Origin".into(), "https://www.youtube.com".to_owned());
    if let Some(vd) = visitor_data {
        headers.insert("X-Goog-Visitor-Id".into(), vd.to_owned());
    }

    if matches!(spec.key, "tv" | "web")
        && let Some(sapisid) = http
            .cookie_value("https://www.youtube.com", "SAPISID")
            .or_else(|| http.cookie_value("https://www.youtube.com", "__Secure-3PAPISID"))
    {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        headers.insert(
            "Authorization".into(),
            compute_sapisidhash("https://www.youtube.com", &sapisid, ts),
        );
        headers.insert("X-Origin".into(), "https://www.youtube.com".to_owned());
    }

    Ok(http.post_json(endpoint, &body, &headers, cancel).await?)
}

#[must_use]
pub fn compute_sapisidhash(origin: &str, sapisid: &str, timestamp_secs: u64) -> String {
    let input = format!("{timestamp_secs} {sapisid} {origin}");
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
    let hex_digest = hex::encode(digest.as_ref());
    format!("SAPISIDHASH {timestamp_secs}_{hex_digest}")
}

async fn expand_manifests(
    info: &mut MediaInfo,
    http: &HttpClient,
    options: &ExtractOptions,
    cancel: &CancellationToken,
) {
    let hls_url = if options.skip_hls_manifest {
        None
    } else {
        info.formats.iter().find_map(|f| {
            if f.protocol == Protocol::Hls {
                Some(f.url.clone())
            } else {
                None
            }
        })
    };
    let dash_url = if options.skip_dash_manifest {
        None
    } else {
        info.formats.iter().find_map(|f| {
            if f.protocol == Protocol::Dash {
                Some(f.url.clone())
            } else {
                None
            }
        })
    };

    let (hls_text, dash_xml) = tokio::join!(
        async {
            if let Some(url) = hls_url.as_deref() {
                http.get_text(url, &info.http_headers, cancel).await.ok()
            } else {
                None
            }
        },
        async {
            if let Some(url) = dash_url.as_deref() {
                http.get_text(url, &info.http_headers, cancel).await.ok()
            } else {
                None
            }
        }
    );

    if let (Some(url), Some(text)) = (hls_url, hls_text)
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
                hls_variant: Some(Box::new(v)),
                ..Default::default()
            });
        }
    }

    if let (Some(url), Some(xml)) = (dash_url, dash_xml)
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
                dash_representation: Some(Box::new(rep)),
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
) -> Result<(MediaInfo, Vec<(usize, String)>), ExtractError> {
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
    let mut pending_ciphers: Vec<(usize, String)> = Vec::new();
    if let Some(streaming) = root.get("streamingData") {
        for key in ["formats", "adaptiveFormats"] {
            if let Some(arr) = streaming.get(key).and_then(Value::as_array) {
                for item in arr {
                    if let Some((fmt, raw_cipher)) = parse_youtube_format(item, &http_headers) {
                        let idx = formats.len();
                        formats.push(fmt);
                        if let Some(c) = raw_cipher {
                            pending_ciphers.push((idx, c));
                        }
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

    let top_thumb = thumbnails.last().map(|t| t.url.clone());

    Ok((
        MediaInfo {
            id: video_id.to_owned(),
            extractor: "youtube".into(),
            extractor_key: "Youtube".into(),
            title: title.clone(),
            track: Some(title),
            artist: uploader.clone(),
            creator: uploader.clone(),
            description,
            uploader: uploader.clone(),
            uploader_id: channel_id.clone(),
            channel: uploader,
            channel_id,
            duration,
            upload_date,
            view_count,
            like_count: None,
            thumbnail: top_thumb,
            webpage_url: format!("https://www.youtube.com/watch?v={video_id}"),
            original_url: original_url.to_owned(),
            is_live,
            ext: "mp4".into(),
            formats,
            thumbnails,
            subtitles,
            chapters: Vec::new(),
            http_headers,
            ..Default::default()
        },
        pending_ciphers,
    ))
}

fn parse_youtube_format(
    item: &Value,
    http_headers: &BTreeMap<String, String>,
) -> Option<(Format, Option<String>)> {
    let itag = item.get("itag").and_then(Value::as_u64)?;
    let mime_raw = item.get("mimeType").and_then(Value::as_str).unwrap_or("");
    let (ext, vcodec, acodec) = parse_mime_type(mime_raw);

    let (url, needs_decipher, raw_cipher) = if let Some(u) = item.get("url").and_then(Value::as_str)
    {
        (u.to_owned(), false, None)
    } else {
        let cipher = item
            .get("signatureCipher")
            .or_else(|| item.get("cipher"))
            .and_then(Value::as_str)?;
        let base = extract_cipher_base_url(cipher)?;
        (base, true, Some(cipher.to_owned()))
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

    Some((
        Format {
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
        },
        raw_cipher,
    ))
}

fn extract_cipher_base_url(cipher: &str) -> Option<String> {
    for (k, v) in url::form_urlencoded::parse(cipher.as_bytes()) {
        if k == "url" {
            return Some(v.into_owned());
        }
    }
    None
}

const PLAYER_JS_TTL: Duration = Duration::from_secs(3600);

fn player_js_cache() -> &'static tokio::sync::RwLock<Option<(Instant, String)>> {
    static CACHE: OnceLock<tokio::sync::RwLock<Option<(Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::RwLock::new(None))
}

async fn get_cached_player_js_url() -> Option<String> {
    let guard = player_js_cache().read().await;
    guard
        .as_ref()
        .filter(|(ts, _)| ts.elapsed() < PLAYER_JS_TTL)
        .map(|(_, url)| url.clone())
}

async fn set_cached_player_js_url(url: String) {
    let mut guard = player_js_cache().write().await;
    *guard = Some((Instant::now(), url));
}

#[allow(clippy::too_many_arguments)]
async fn resolve_js_challenges(
    info: &mut MediaInfo,
    ciphers: &[(usize, String)],
    initial_player_js: Option<&str>,
    solve_n_param: bool,
    cached_watch_html: &mut Option<String>,
    http: &HttpClient,
    options: &ExtractOptions,
    js_solver: &Arc<dyn JsChallengeSolver>,
    cancel: &CancellationToken,
) {
    let has_n_params = solve_n_param
        && info
            .formats
            .iter()
            .any(|f| !f.needs_decipher && extract_n_query_param(&f.url).is_some());
    if ciphers.is_empty() && !has_n_params {
        return;
    }

    let mut player_url_owned = initial_player_js.map(str::to_owned);
    if let Some(ref u) = player_url_owned {
        set_cached_player_js_url(u.clone()).await;
    } else {
        player_url_owned = get_cached_player_js_url().await;
    }

    if player_url_owned.is_none() {
        if cached_watch_html.is_none() {
            let watch_url = format!(
                "https://www.youtube.com/watch?v={}&bpctr=9999999999&has_verified=1",
                info.id
            );
            if let Ok(html) = http
                .get_text(&watch_url, &options.extra_headers, cancel)
                .await
            {
                *cached_watch_html = Some(html);
            }
        }
        if let Some(html) = cached_watch_html.as_deref()
            && let Some(u) = extract_player_js_url(html)
        {
            set_cached_player_js_url(u.clone()).await;
            player_url_owned = Some(u);
        }
    }

    let player_url = player_url_owned.as_deref().unwrap_or("");
    if player_url.is_empty() {
        return;
    }

    for (idx, cipher) in ciphers {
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
        if let (Some(base), Some(raw_sig)) = (base_url, sig)
            && let Some(deciphered) = js_solver
                .decipher_signature(player_url, &raw_sig, http, cancel)
                .await
        {
            let sep = if base.contains('?') { '&' } else { '?' };
            if let Some(fmt) = info.formats.get_mut(*idx) {
                fmt.url = format!("{base}{sep}{sp}={deciphered}");
                fmt.needs_decipher = false;
            }
        }
    }

    if solve_n_param {
        let mut solved_n: HashMap<String, Option<String>> = HashMap::new();
        for fmt in &mut info.formats {
            if fmt.needs_decipher {
                continue;
            }
            if let Some(n_val) = extract_n_query_param(&fmt.url) {
                let solved = if let Some(cached) = solved_n.get(&n_val) {
                    cached.clone()
                } else {
                    let res = js_solver
                        .decipher_n_param(player_url, &n_val, http, cancel)
                        .await;
                    solved_n.insert(n_val.clone(), res.clone());
                    res
                };
                if let Some(solved) = solved
                    && solved != n_val
                {
                    fmt.url = replace_query_param(&fmt.url, "n", &solved);
                }
            }
        }
    }
}

fn is_query_unreserved(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

fn extract_n_query_param(raw_url: &str) -> Option<String> {
    let q_pos = raw_url.find('?')?;
    let after_q = &raw_url[q_pos + 1..];
    let query = after_q.split('#').next().unwrap_or(after_q);
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("n=") {
            if !val.contains('%') && !val.contains('+') {
                return Some(val.to_owned());
            }
            break;
        } else if pair == "n" {
            return Some(String::new());
        }
    }
    if !query.contains('%') {
        return None;
    }
    let parsed = Url::parse(raw_url).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.into_owned())
}

fn replace_query_param(raw_url: &str, key: &str, new_val: &str) -> String {
    if is_query_unreserved(key)
        && is_query_unreserved(new_val)
        && let Some(q_pos) = raw_url.find('?')
    {
        let query_start = q_pos + 1;
        let query_end = raw_url[query_start..]
            .find('#')
            .map_or(raw_url.len(), |i| query_start + i);
        let query = &raw_url[query_start..query_end];
        let mut out = String::with_capacity(raw_url.len() + new_val.len());
        out.push_str(&raw_url[..query_start]);
        let mut replaced = false;
        for (i, pair) in query.split('&').enumerate() {
            if i > 0 {
                out.push('&');
            }
            if pair == key
                || (pair.starts_with(key) && pair.as_bytes().get(key.len()) == Some(&b'='))
            {
                out.push_str(key);
                out.push('=');
                out.push_str(new_val);
                replaced = true;
            } else {
                out.push_str(pair);
            }
        }
        if replaced {
            out.push_str(&raw_url[query_end..]);
            return out;
        }
    }

    let Ok(mut parsed) = Url::parse(raw_url) else {
        return raw_url.to_owned();
    };
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            if k == key {
                (k.into_owned(), new_val.to_owned())
            } else {
                (k.into_owned(), v.into_owned())
            }
        })
        .collect();
    {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
    }
    parsed.to_string()
}

fn extract_player_js_url(html: &str) -> Option<String> {
    static JS_URL_RE: OnceLock<Regex> = OnceLock::new();
    let re = JS_URL_RE.get_or_init(|| {
        Regex::new(r#""(?:jsUrl|PLAYER_JS_URL)"\s*:\s*"([^"]+/base\.js)""#).expect("valid regex")
    });
    re.captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().replace("\\/", "/"))
}

#[must_use]
pub fn extract_playlist_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    let stripped = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("m."))
        .unwrap_or(&host);
    if (stripped == "youtube.com" || stripped.ends_with(".youtube.com"))
        && let Some((_, list)) = url.query_pairs().find(|(k, _)| k == "list")
    {
        let trimmed = list.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

async fn extract_playlist(
    list_id: &str,
    original_url: &str,
    http: &HttpClient,
    options: &ExtractOptions,
    cancel: &CancellationToken,
) -> Result<PlaylistInfo, ExtractError> {
    let body = json!({
        "browseId": format!("VL{list_id}"),
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20260708.00.00",
                "hl": "en",
                "gl": "US"
            }
        }
    });
    let mut headers = options.extra_headers.clone();
    headers.insert("X-YouTube-Client-Name".into(), "1".into());
    headers.insert("X-YouTube-Client-Version".into(), "2.20260708.00.00".into());
    headers.insert("Origin".into(), "https://www.youtube.com".into());

    if let Ok(json) = http
        .post_json::<_, Value>(
            "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false",
            &body,
            &headers,
            cancel,
        )
        .await
    {
        let pl = parse_playlist_browse_response(list_id, original_url, &json);
        if !pl.entries.is_empty() {
            return Ok(pl);
        }
    }

    let pl_url = format!("https://www.youtube.com/playlist?list={list_id}");
    let html = http
        .get_text(&pl_url, &options.extra_headers, cancel)
        .await?;
    let data = extract_initial_data(&html).ok_or_else(|| ExtractError::ExtractionFailed {
        extractor: "youtube",
        message: format!("could not extract YouTube playlist data for '{list_id}'"),
    })?;
    Ok(parse_playlist_browse_response(list_id, original_url, &data))
}

#[must_use]
pub fn extract_initial_data(html: &str) -> Option<Value> {
    for marker in ["var ytInitialData = ", "window[\"ytInitialData\"] = "] {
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

#[must_use]
pub fn parse_playlist_browse_response(
    list_id: &str,
    original_url: &str,
    root: &Value,
) -> PlaylistInfo {
    let title = root
        .pointer("/metadata/playlistMetadataRenderer/title")
        .or_else(|| root.pointer("/header/playlistHeaderRenderer/title/simpleText"))
        .and_then(Value::as_str)
        .unwrap_or(list_id)
        .to_owned();

    let uploader = root
        .pointer("/header/playlistHeaderRenderer/ownerText/runs/0/text")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut entries = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    collect_playlist_renderers(root, &mut entries, &mut seen_ids);
    let playlist_count = Some(entries.len());

    PlaylistInfo {
        id: list_id.to_owned(),
        extractor: "youtube".into(),
        extractor_key: "Youtube".into(),
        title,
        uploader,
        webpage_url: original_url.to_owned(),
        playlist_count,
        entries,
    }
}

fn collect_playlist_renderers(
    val: &Value,
    entries: &mut Vec<PlaylistEntry>,
    seen_ids: &mut std::collections::HashSet<String>,
) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                collect_playlist_renderers(item, entries, seen_ids);
            }
        }
        Value::Object(map) => {
            if let Some(renderer) = map
                .get("playlistVideoRenderer")
                .or_else(|| map.get("playlistPanelVideoRenderer"))
                && let Some(vid) = renderer.get("videoId").and_then(Value::as_str)
                && seen_ids.insert(vid.to_owned())
            {
                let title = renderer
                    .pointer("/title/runs/0/text")
                    .or_else(|| renderer.pointer("/title/simpleText"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let duration = renderer
                    .get("lengthSeconds")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| {
                        renderer
                            .pointer("/lengthText/simpleText")
                            .and_then(Value::as_str)
                            .and_then(parse_duration_text)
                    });
                let uploader = renderer
                    .pointer("/shortBylineText/runs/0/text")
                    .or_else(|| renderer.pointer("/longBylineText/runs/0/text"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let watch_url = format!("https://www.youtube.com/watch?v={vid}");
                let thumb = format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg");
                entries.push(PlaylistEntry {
                    id: vid.to_owned(),
                    title,
                    url: watch_url.clone(),
                    duration,
                    webpage_url: Some(watch_url),
                    uploader: uploader.clone(),
                    channel: uploader,
                    thumbnail: Some(thumb),
                    ..Default::default()
                });
                return;
            }

            if let Some(lockup) = map.get("lockupViewModel")
                && let Some(entry) = parse_lockup_video_entry(lockup, seen_ids)
            {
                entries.push(entry);
                return;
            }

            for child in map.values() {
                collect_playlist_renderers(child, entries, seen_ids);
            }
        }
        _ => {}
    }
}

fn parse_lockup_video_entry(
    lockup: &Value,
    seen_ids: &mut std::collections::HashSet<String>,
) -> Option<PlaylistEntry> {
    let content_type = lockup.get("contentType").and_then(Value::as_str);
    if let Some(ct) = content_type
        && ct != "LOCKUP_CONTENT_TYPE_VIDEO"
    {
        return None;
    }

    let vid = lockup
        .get("contentId")
        .and_then(Value::as_str)
        .or_else(|| {
            lockup
                .pointer(
                    "/rendererContext/commandContext/onTap/innertubeCommand/watchEndpoint/videoId",
                )
                .and_then(Value::as_str)
        })
        .and_then(validate_video_id)?;

    if !seen_ids.insert(vid.clone()) {
        return None;
    }

    let title = lockup
        .pointer("/metadata/lockupMetadataViewModel/title/content")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader = lockup
        .pointer("/metadata/lockupMetadataViewModel/metadata/contentMetadataViewModel/metadataRows/0/metadataParts/0/text/content")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let duration = extract_lockup_duration(lockup);
    let thumb = lockup
        .pointer("/contentImage/thumbnailViewModel/image/sources")
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|s| s.get("url"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| Some(format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg")));

    let watch_url = format!("https://www.youtube.com/watch?v={vid}");
    Some(PlaylistEntry {
        id: vid,
        title,
        url: watch_url.clone(),
        duration,
        webpage_url: Some(watch_url),
        uploader: uploader.clone(),
        channel: uploader,
        thumbnail: thumb,
        ..Default::default()
    })
}

fn extract_lockup_duration(lockup: &Value) -> Option<f64> {
    let overlays = lockup
        .pointer("/contentImage/thumbnailViewModel/overlays")
        .and_then(Value::as_array)?;
    for ov in overlays {
        if let Some(badges) = ov
            .pointer("/thumbnailBottomOverlayViewModel/badges")
            .and_then(Value::as_array)
        {
            for badge in badges {
                if let Some(txt) = badge
                    .pointer("/thumbnailBadgeViewModel/text")
                    .and_then(Value::as_str)
                    && let Some(secs) = parse_duration_text(txt)
                {
                    return Some(secs);
                }
            }
        }
    }
    None
}

pub async fn search_youtube(
    query: &str,
    limit: usize,
    raw_spec: &str,
    http: &HttpClient,
    options: &ExtractOptions,
    cancel: &CancellationToken,
) -> Result<ExtractResult, ExtractError> {
    let trimmed = query.trim();
    let cap = limit.clamp(1, 50);
    if trimmed.is_empty() {
        return Ok(ExtractResult::Playlist(Box::new(PlaylistInfo {
            id: raw_spec.to_owned(),
            extractor: "youtube:search".into(),
            extractor_key: "YoutubeSearch".into(),
            title: String::new(),
            uploader: None,
            webpage_url: raw_spec.to_owned(),
            playlist_count: Some(0),
            entries: Vec::new(),
        })));
    }

    let body = json!({
        "query": trimmed,
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250310.00.00",
                "hl": "en",
                "gl": "US"
            }
        }
    });
    let mut headers = options.extra_headers.clone();
    headers.insert("X-YouTube-Client-Name".into(), "1".into());
    headers.insert("X-YouTube-Client-Version".into(), "2.20250310.00.00".into());
    headers.insert("Origin".into(), "https://www.youtube.com".into());

    let root: Value = http
        .post_json(
            "https://www.youtube.com/youtubei/v1/search?prettyPrint=false",
            &body,
            &headers,
            cancel,
        )
        .await?;

    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    collect_search_renderers(&root, &mut entries, &mut seen, cap);
    let count = entries.len();

    Ok(ExtractResult::Playlist(Box::new(PlaylistInfo {
        id: raw_spec.to_owned(),
        extractor: "youtube:search".into(),
        extractor_key: "YoutubeSearch".into(),
        title: trimmed.to_owned(),
        uploader: None,
        webpage_url: raw_spec.to_owned(),
        playlist_count: Some(count),
        entries,
    })))
}

fn collect_search_renderers(
    val: &Value,
    entries: &mut Vec<PlaylistEntry>,
    seen: &mut std::collections::HashSet<String>,
    limit: usize,
) {
    if entries.len() >= limit {
        return;
    }
    match val {
        Value::Array(arr) => {
            for item in arr {
                if entries.len() >= limit {
                    break;
                }
                collect_search_renderers(item, entries, seen, limit);
            }
        }
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer")
                && let Some(vid) = vr
                    .get("videoId")
                    .and_then(Value::as_str)
                    .and_then(validate_video_id)
                && seen.insert(vid.clone())
            {
                let title = vr
                    .pointer("/title/runs/0/text")
                    .or_else(|| vr.pointer("/title/simpleText"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let duration = vr
                    .pointer("/lengthText/simpleText")
                    .and_then(Value::as_str)
                    .and_then(parse_duration_text);
                let uploader = vr
                    .pointer("/ownerText/runs/0/text")
                    .or_else(|| vr.pointer("/shortBylineText/runs/0/text"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let mut thumbnails = Vec::new();
                if let Some(arr) = vr
                    .pointer("/thumbnail/thumbnails")
                    .and_then(Value::as_array)
                {
                    for t in arr {
                        if let Some(u) = t.get("url").and_then(Value::as_str) {
                            thumbnails.push(Thumbnail {
                                url: u.to_owned(),
                                width: t.get("width").and_then(Value::as_u64).map(|v| v as u32),
                                height: t.get("height").and_then(Value::as_u64).map(|v| v as u32),
                                ..Default::default()
                            });
                        }
                    }
                }
                let thumb = thumbnails
                    .last()
                    .map(|t| t.url.clone())
                    .or_else(|| Some(format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg")));
                let watch_url = format!("https://www.youtube.com/watch?v={vid}");
                entries.push(PlaylistEntry {
                    id: vid,
                    title,
                    url: watch_url.clone(),
                    duration,
                    webpage_url: Some(watch_url),
                    uploader: uploader.clone(),
                    channel: uploader,
                    thumbnail: thumb,
                    thumbnails,
                    ..Default::default()
                });
                return;
            }
            if let Some(lockup) = map.get("lockupViewModel")
                && let Some(entry) = parse_lockup_video_entry(lockup, seen)
            {
                entries.push(entry);
                return;
            }
            for child in map.values() {
                if entries.len() >= limit {
                    break;
                }
                collect_search_renderers(child, entries, seen, limit);
            }
        }
        _ => {}
    }
}

pub(crate) fn parse_duration_text(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.contains(':') {
        return None;
    }
    let mut total = 0_u64;
    for part in trimmed.split(':') {
        let n: u64 = part.trim().parse().ok()?;
        total = total.saturating_mul(60).saturating_add(n);
    }
    Some(total as f64)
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
    let sub = s.trim_start();
    if !sub.starts_with('{') {
        return None;
    }

    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, &b) in sub.as_bytes().iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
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

        let (info, ciphers) = parse_player_response(
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            &fixture,
            Some("TestUA"),
        )
        .unwrap();
        assert_eq!(ciphers, []);
        let _ = NoopJsSolver;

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

    #[test]
    fn parses_youtube_playlist_browse_fixture() {
        let fixture = serde_json::json!({
            "metadata": {
                "playlistMetadataRenderer": { "title": "My Rust Playlist" }
            },
            "header": {
                "playlistHeaderRenderer": {
                    "ownerText": { "runs": [{ "text": "ChannelOwner" }] }
                }
            },
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "playlistVideoListRenderer": {
                                    "contents": [
                                        {
                                            "playlistVideoRenderer": {
                                                "videoId": "dQw4w9WgXcQ",
                                                "title": { "runs": [{ "text": "First Video" }] },
                                                "lengthSeconds": "213"
                                            }
                                        },
                                        {
                                            "playlistVideoRenderer": {
                                                "videoId": "9bZkp7q19f0",
                                                "title": { "simpleText": "Second Video" },
                                                "lengthSeconds": "252"
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let pl = parse_playlist_browse_response(
            "PL12345",
            "https://www.youtube.com/playlist?list=PL12345",
            &fixture,
        );
        assert_eq!(pl.title, "My Rust Playlist");
        assert_eq!(pl.uploader.as_deref(), Some("ChannelOwner"));
        assert_eq!(pl.entries.len(), 2);
        assert_eq!(pl.entries[0].id, "dQw4w9WgXcQ");
        assert_eq!(
            pl.entries[1].url,
            "https://www.youtube.com/watch?v=9bZkp7q19f0"
        );
    }

    #[test]
    fn rewrites_n_query_param_cleanly() {
        let u = "https://rr1.googlevideo.com/videoplayback?itag=18&n=oldN&ratebypass=yes";
        assert_eq!(extract_n_query_param(u).as_deref(), Some("oldN"));
        let replaced = replace_query_param(u, "n", "newN");
        assert!(replaced.contains("n=newN"));
        assert!(!replaced.contains("oldN"));
    }

    #[test]
    fn computes_deterministic_sapisidhash() {
        let auth = compute_sapisidhash("https://www.youtube.com", "my_sapisid", 1_700_000_000);
        assert!(auth.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(auth.len(), "SAPISIDHASH 1700000000_".len() + 40);
    }

    #[test]
    fn parses_lockup_view_model_playlist_entries() {
        let fixture = serde_json::json!({
            "metadata": { "playlistMetadataRenderer": { "title": "Hits" } },
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "itemSectionRenderer": {
                                            "contents": [{
                                                "lockupViewModel": {
                                                    "contentId": "fOT0BUpITw8",
                                                    "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                                    "metadata": {
                                                        "lockupMetadataViewModel": {
                                                            "title": { "content": "Song Name" }
                                                        }
                                                    },
                                                    "contentImage": {
                                                        "thumbnailViewModel": {
                                                            "overlays": [{
                                                                "thumbnailBottomOverlayViewModel": {
                                                                    "badges": [{
                                                                        "thumbnailBadgeViewModel": {
                                                                            "text": "3:55"
                                                                        }
                                                                    }]
                                                                }
                                                            }]
                                                        }
                                                    }
                                                }
                                            }]
                                        }
                                    }]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let pl = parse_playlist_browse_response(
            "PLtest",
            "https://www.youtube.com/playlist?list=PLtest",
            &fixture,
        );
        assert_eq!(pl.playlist_count, Some(1));
        assert_eq!(pl.entries.len(), 1);
        assert_eq!(pl.entries[0].id, "fOT0BUpITw8");
        assert_eq!(pl.entries[0].title.as_deref(), Some("Song Name"));
        assert_eq!(pl.entries[0].duration, Some(235.0));
    }

    #[test]
    fn resolves_po_token_per_client_and_globally() {
        assert_eq!(
            resolve_po_token_for_client(Some("ios+tok_ios,android_vr.gvs+tok_vr"), "ios"),
            Some("tok_ios")
        );
        assert_eq!(
            resolve_po_token_for_client(Some("ios+tok_ios,android_vr.gvs+tok_vr"), "android_vr"),
            Some("tok_vr")
        );
        assert_eq!(
            resolve_po_token_for_client(Some("ios+tok_ios"), "web"),
            None
        );
        assert_eq!(
            resolve_po_token_for_client(Some("raw_global_token"), "android_vr"),
            Some("raw_global_token")
        );
        assert!(client_user_agent_for_key("ios").is_some_and(|ua| ua.contains("20.10.4")));
    }
}
