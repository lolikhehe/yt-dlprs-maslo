use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{Format, MediaInfo, PlaylistEntry, PlaylistInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::manifest_util::slice_balanced_json_value;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

const SOUNDCLOUD_HOSTS: &[&str] = &["soundcloud.com", "on.soundcloud.com"];

#[derive(Debug, Default)]
pub struct SoundCloudExtractor;

impl SoundCloudExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for SoundCloudExtractor {
    fn name(&self) -> &'static str {
        "soundcloud"
    }

    fn hosts(&self) -> &'static [&'static str] {
        SOUNDCLOUD_HOSTS
    }

    fn matches(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let stripped = host
            .get(..4)
            .filter(|p| p.eq_ignore_ascii_case("www."))
            .map_or(host, |_| &host[4..]);
        if !stripped.eq_ignore_ascii_case("soundcloud.com")
            && !stripped.eq_ignore_ascii_case("on.soundcloud.com")
        {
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
            let html = http
                .get_text(url.as_str(), &options.extra_headers, cancel)
                .await?;
            let hydration =
                extract_sc_hydration(&html).ok_or_else(|| ExtractError::ExtractionFailed {
                    extractor: "soundcloud",
                    message: format!("could not locate SoundCloud hydration data on '{url}'"),
                })?;

            let mut result = parse_sc_hydration(url.as_str(), &hydration, &options.extra_headers)?;

            if let ExtractResult::Video(ref mut info) = result {
                let mut client_id = extract_client_id(&html);
                if client_id.is_none() {
                    client_id = discover_client_id_from_html_scripts(
                        &html,
                        http,
                        &options.extra_headers,
                        cancel,
                        false,
                    )
                    .await;
                }
                resolve_transcoding_endpoints(
                    info,
                    client_id.as_deref(),
                    Some(&html),
                    http,
                    &options.extra_headers,
                    cancel,
                )
                .await?;
            }

            Ok(result)
        })
    }
}

pub async fn search_soundcloud(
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
            extractor: "soundcloud:search".into(),
            extractor_key: "SoundcloudSearch".into(),
            title: String::new(),
            uploader: None,
            webpage_url: raw_spec.to_owned(),
            playlist_count: Some(0),
            entries: Vec::new(),
        })));
    }

    let cid = discover_soundcloud_client_id(http, &options.extra_headers, cancel)
        .await
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "soundcloud",
            message: "could not discover SoundCloud client_id for search".into(),
        })?;
    let fetch_limit = (cap.saturating_mul(3)).clamp(10, 50);
    let limit_str = fetch_limit.to_string();
    let search_url = Url::parse_with_params(
        "https://api-v2.soundcloud.com/search/tracks",
        &[
            ("q", trimmed),
            ("limit", limit_str.as_str()),
            ("client_id", cid.as_str()),
        ],
    )
    .map_err(|e| ExtractError::ExtractionFailed {
        extractor: "soundcloud",
        message: e.to_string(),
    })?;

    let root: Value = http
        .get_json(search_url.as_str(), &options.extra_headers, cancel)
        .await?;
    let entries = root
        .get("collection")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| parse_sc_search_entries(items, cap));

    let count = entries.len();
    Ok(ExtractResult::Playlist(Box::new(PlaylistInfo {
        id: raw_spec.to_owned(),
        extractor: "soundcloud:search".into(),
        extractor_key: "SoundcloudSearch".into(),
        title: trimmed.to_owned(),
        uploader: None,
        webpage_url: raw_spec.to_owned(),
        playlist_count: Some(count),
        entries,
    })))
}

fn is_encrypted_transcoding(tr: &Value) -> bool {
    let proto_raw = tr
        .pointer("/format/protocol")
        .and_then(Value::as_str)
        .unwrap_or("progressive");
    let url = tr.get("url").and_then(Value::as_str).unwrap_or("");
    proto_raw.contains("encrypted") || url.contains("encrypted-hls")
}

fn is_abr_transcoding(tr: &Value) -> bool {
    let preset = tr.get("preset").and_then(Value::as_str).unwrap_or("");
    let mime = tr
        .pointer("/format/mime_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    preset.starts_with("abr") || mime.contains("mpegurl")
}

/// Rank `SoundCloud` search hits so full unencrypted tracks (0) come before
/// 30-second Go+ previews (1) and DRM-only/blocked entries (2).
fn search_track_playability_rank(tr: &Value) -> u8 {
    let policy = tr.get("policy").and_then(Value::as_str).unwrap_or("");
    if policy.eq_ignore_ascii_case("BLOCK") {
        return 2;
    }
    let is_snip = policy.eq_ignore_ascii_case("SNIP");

    if let Some(transcodings) = tr.pointer("/media/transcodings").and_then(Value::as_array) {
        let has_full_unencrypted = !is_snip
            && transcodings.iter().any(|t| {
                !is_encrypted_transcoding(t)
                    && !t.get("snipped").and_then(Value::as_bool).unwrap_or(false)
            });
        if has_full_unencrypted {
            return 0;
        }
        let has_any_unencrypted = transcodings.iter().any(|t| !is_encrypted_transcoding(t));
        return if has_any_unencrypted { 1 } else { 2 };
    }

    u8::from(is_snip)
}

fn parse_sc_search_entries(items: &[Value], cap: usize) -> Vec<PlaylistEntry> {
    let mut ranked: Vec<(u8, PlaylistEntry)> = Vec::with_capacity(items.len());
    for tr in items {
        let Some(tid) = tr.get("id").and_then(Value::as_u64).map(|n| n.to_string()) else {
            continue;
        };
        let Some(turl) = tr.get("permalink_url").and_then(Value::as_str) else {
            continue;
        };
        let track_title = tr.get("title").and_then(Value::as_str).map(str::to_owned);
        let track_dur = tr
            .get("duration")
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0);
        let uploader = tr
            .pointer("/user/username")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let thumb = tr
            .get("artwork_url")
            .and_then(Value::as_str)
            .map(|a| a.replace("-large.", "-t500x500."));
        let genres = tr
            .get("genre")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(|g| vec![g.to_owned()]);
        let rank = search_track_playability_rank(tr);
        ranked.push((
            rank,
            PlaylistEntry {
                id: tid,
                title: track_title,
                url: turl.to_owned(),
                duration: track_dur,
                webpage_url: Some(turl.to_owned()),
                uploader: uploader.clone(),
                artist: uploader,
                thumbnail: thumb,
                genres,
                ..Default::default()
            },
        ));
    }
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked
        .into_iter()
        .take(cap)
        .map(|(_, entry)| entry)
        .collect()
}

#[must_use]
pub fn extract_sc_hydration(html: &str) -> Option<Value> {
    for marker in [
        "window.__sc_hydration = ",
        "window.__sc_hydration=",
        "__sc_hydration = ",
    ] {
        if let Some(idx) = html.find(marker)
            && let Some(slice) = slice_balanced_json_value(&html[idx + marker.len()..], '[', ']')
            && let Ok(val) = serde_json::from_str::<Value>(slice)
        {
            return Some(val);
        }
    }
    None
}

fn cached_client_id_lock() -> &'static tokio::sync::RwLock<Option<String>> {
    static CACHE: OnceLock<tokio::sync::RwLock<Option<String>>> = OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::RwLock::new(None))
}

fn client_id_discovery_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn extract_client_id(text: &str) -> Option<String> {
    static CLIENT_ID_RE: OnceLock<Regex> = OnceLock::new();
    let re = CLIENT_ID_RE.get_or_init(|| {
        Regex::new(r#"(?:client_id\s*[:=]\s*["']|client_id=)([A-Za-z0-9]{20,40})"#)
            .expect("valid client_id regex")
    });
    re.captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

fn extract_asset_script_urls(html: &str) -> Vec<String> {
    static SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
    let re = SCRIPT_RE.get_or_init(|| {
        Regex::new(r#"src=["'](https://a-v2\.sndcdn\.com/assets/[^"']+\.js)["']"#)
            .expect("valid script regex")
    });
    re.captures_iter(html)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_owned()))
        .collect()
}

pub(crate) async fn discover_soundcloud_client_id(
    http: &HttpClient,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) -> Option<String> {
    {
        let guard = cached_client_id_lock().read().await;
        if let Some(cid) = guard.as_ref() {
            return Some(cid.clone());
        }
    }

    let _flight = client_id_discovery_lock().lock().await;
    {
        let guard = cached_client_id_lock().read().await;
        if let Some(cid) = guard.as_ref() {
            return Some(cid.clone());
        }
    }

    let html = http
        .get_text("https://soundcloud.com/discover", headers, cancel)
        .await
        .ok()?;
    if let Some(cid) = extract_client_id(&html) {
        let mut guard = cached_client_id_lock().write().await;
        *guard = Some(cid.clone());
        return Some(cid);
    }
    scan_html_scripts_for_client_id(&html, http, headers, cancel).await
}

async fn discover_client_id_from_html_scripts(
    html: &str,
    http: &HttpClient,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
    force_refresh: bool,
) -> Option<String> {
    if !force_refresh {
        let guard = cached_client_id_lock().read().await;
        if let Some(cid) = guard.as_ref() {
            return Some(cid.clone());
        }
    }

    let _flight = client_id_discovery_lock().lock().await;
    if !force_refresh {
        let guard = cached_client_id_lock().read().await;
        if let Some(cid) = guard.as_ref() {
            return Some(cid.clone());
        }
    }

    scan_html_scripts_for_client_id(html, http, headers, cancel).await
}

async fn scan_html_scripts_for_client_id(
    html: &str,
    http: &HttpClient,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) -> Option<String> {
    let scripts = extract_asset_script_urls(html);
    for script_url in scripts.into_iter().rev().take(8) {
        if let Ok(js) = http.get_text(&script_url, headers, cancel).await
            && let Some(cid) = extract_client_id(&js)
        {
            let mut guard = cached_client_id_lock().write().await;
            *guard = Some(cid.clone());
            return Some(cid);
        }
    }
    None
}

fn build_transcoding_query_url(base_url: &str, cid: Option<&str>) -> String {
    if let Some(cid) = cid {
        let sep = if base_url.contains('?') { '&' } else { '?' };
        format!("{base_url}{sep}client_id={cid}")
    } else {
        base_url.to_owned()
    }
}

async fn resolve_transcoding_endpoints(
    info: &mut MediaInfo,
    initial_client_id: Option<&str>,
    html_opt: Option<&str>,
    http: &HttpClient,
    headers: &BTreeMap<String, String>,
    cancel: &CancellationToken,
) -> Result<(), ExtractError> {
    let pending: Vec<usize> = info
        .formats
        .iter()
        .enumerate()
        .filter(|(_, fmt)| fmt.url.contains("api-v2.soundcloud.com/media/"))
        .map(|(idx, _)| idx)
        .collect();

    if let Some((&first_idx, rest_indices)) = pending.split_first() {
        let mut active_cid = initial_client_id.map(str::to_owned);
        let mut refreshed = false;

        // Resolve the first transcoding sequentially so any stale client_id is refreshed once.
        for attempt in 0..2 {
            let query_url =
                build_transcoding_query_url(&info.formats[first_idx].url, active_cid.as_deref());
            match http.get_json::<Value>(&query_url, headers, cancel).await {
                Ok(resp) => {
                    if let Some(resolved) = resp.get("url").and_then(Value::as_str) {
                        let fmt = &mut info.formats[first_idx];
                        resolved.clone_into(&mut fmt.url);
                        if fmt.protocol == Protocol::Hls {
                            fmt.manifest_url = Some(resolved.to_owned());
                        }
                        break;
                    }
                }
                Err(err) if attempt == 0 && !refreshed => {
                    tracing::debug!(error = %err, "SoundCloud transcoding request failed, refreshing client_id");
                    refreshed = true;
                    if let Some(html) = html_opt
                        && let Some(new_cid) =
                            discover_client_id_from_html_scripts(html, http, headers, cancel, true)
                                .await
                    {
                        active_cid = Some(new_cid);
                        continue;
                    }
                }
                Err(err) => {
                    tracing::debug!(error = %err, "SoundCloud transcoding request failed");
                }
            }
            break;
        }

        // Resolve remaining transcodings concurrently with the validated client_id.
        if !rest_indices.is_empty() {
            let shared_headers = Arc::new(headers.clone());
            let mut join_set = tokio::task::JoinSet::new();
            for &idx in rest_indices {
                let query_url =
                    build_transcoding_query_url(&info.formats[idx].url, active_cid.as_deref());
                let http_c = http.clone();
                let headers_c = Arc::clone(&shared_headers);
                let cancel_c = cancel.clone();
                join_set.spawn(async move {
                    let res = http_c
                        .get_json::<Value>(&query_url, &headers_c, &cancel_c)
                        .await;
                    (idx, res)
                });
            }

            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((idx, Ok(resp))) => {
                        if let Some(resolved) = resp.get("url").and_then(Value::as_str) {
                            let fmt = &mut info.formats[idx];
                            resolved.clone_into(&mut fmt.url);
                            if fmt.protocol == Protocol::Hls {
                                fmt.manifest_url = Some(resolved.to_owned());
                            }
                        }
                    }
                    Ok((_, Err(err))) => {
                        tracing::debug!(error = %err, "SoundCloud transcoding request failed");
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "SoundCloud transcoding task panicked");
                    }
                }
            }
        }
    }

    info.formats
        .retain(|f| !f.url.contains("api-v2.soundcloud.com/media/"));
    if info.formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "soundcloud",
            message: "failed to resolve SoundCloud stream URLs (HTTP 401/missing client_id)".into(),
        });
    }

    Ok(())
}

pub fn parse_sc_hydration(
    original_url: &str,
    hydration: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<ExtractResult, ExtractError> {
    let items = hydration
        .as_array()
        .ok_or_else(|| ExtractError::ExtractionFailed {
            extractor: "soundcloud",
            message: "SoundCloud hydration payload is not an array".into(),
        })?;

    if let Some(sound) = find_hydratable(items, "sound") {
        let info = parse_sound_object(original_url, sound, headers)?;
        return Ok(ExtractResult::Video(Box::new(info)));
    }

    if let Some(playlist) = find_hydratable(items, "playlist") {
        let pl = parse_playlist_object(original_url, playlist);
        return Ok(ExtractResult::Playlist(Box::new(pl)));
    }

    Err(ExtractError::ExtractionFailed {
        extractor: "soundcloud",
        message: format!("no sound or playlist entry in SoundCloud hydration for '{original_url}'"),
    })
}

fn find_hydratable<'a>(items: &'a [Value], kind: &str) -> Option<&'a Value> {
    items.iter().find_map(|entry| {
        if entry.get("hydratable").and_then(Value::as_str) == Some(kind) {
            entry.get("data").filter(|d| !d.is_null())
        } else {
            None
        }
    })
}

fn parse_sound_object(
    original_url: &str,
    data: &Value,
    headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    let id = data
        .get("id")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "track".to_owned());

    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let description = data
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let duration = data
        .get("duration")
        .and_then(Value::as_f64)
        .map(|ms| ms / 1000.0);
    let view_count = data.get("playback_count").and_then(Value::as_u64);
    let like_count = data.get("likes_count").and_then(Value::as_u64);
    let uploader = data
        .pointer("/user/username")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let uploader_id = data
        .pointer("/user/permalink")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let webpage_url = data
        .get("permalink_url")
        .and_then(Value::as_str)
        .unwrap_or(original_url)
        .to_owned();

    let mut thumbnails = Vec::new();
    if let Some(art) = data.get("artwork_url").and_then(Value::as_str) {
        let hi_res = art.replace("-large.", "-t500x500.");
        thumbnails.push(Thumbnail {
            id: Some("t500x500".into()),
            url: hi_res,
            width: Some(500),
            height: Some(500),
            ..Default::default()
        });
    }

    let track_auth = data
        .get("track_authorization")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let mut formats = Vec::new();
    if let Some(transcodings) = data
        .pointer("/media/transcodings")
        .and_then(Value::as_array)
    {
        let has_unencrypted = transcodings.iter().any(|tr| !is_encrypted_transcoding(tr));
        if !transcodings.is_empty() && !has_unencrypted {
            return Err(ExtractError::Unavailable {
                extractor: "soundcloud",
                reason: format!("SoundCloud track '{id}' only provides DRM-encrypted streams"),
            });
        }
        let has_direct_unencrypted = transcodings
            .iter()
            .any(|tr| !is_encrypted_transcoding(tr) && !is_abr_transcoding(tr));

        for (idx, tr) in transcodings.iter().enumerate() {
            let Some(raw_url) = tr.get("url").and_then(Value::as_str) else {
                continue;
            };
            if is_encrypted_transcoding(tr) {
                continue;
            }
            if has_direct_unencrypted && is_abr_transcoding(tr) {
                continue;
            }
            let preset = tr.get("preset").and_then(Value::as_str).unwrap_or("audio");
            let proto_raw = tr
                .pointer("/format/protocol")
                .and_then(Value::as_str)
                .unwrap_or("progressive");
            let mime = tr
                .pointer("/format/mime_type")
                .and_then(Value::as_str)
                .unwrap_or("audio/mpeg");

            let protocol = if proto_raw.contains("hls") {
                Protocol::Hls
            } else {
                Protocol::Http
            };

            let (ext, acodec, abr) = if mime.contains("opus") || preset.starts_with("opus") {
                ("opus", "opus", Some(64.0))
            } else if mime.contains("mp4") || preset.starts_with("aac") {
                let rate = if preset.contains("96") {
                    96.0
                } else if preset.contains("256") {
                    256.0
                } else {
                    160.0
                };
                ("m4a", "aac", Some(rate))
            } else {
                ("mp3", "mp3", Some(128.0))
            };

            let stream_url = if let Some(auth) = track_auth
                && !raw_url.contains("track_authorization=")
            {
                let sep = if raw_url.contains('?') { '&' } else { '?' };
                format!("{raw_url}{sep}track_authorization={auth}")
            } else {
                raw_url.to_owned()
            };

            let format_id = format!("{proto_raw}_{preset}_{idx}");
            formats.push(Format {
                format_id,
                format_note: Some(preset.to_owned()),
                ext: ext.to_owned(),
                url: stream_url,
                protocol,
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
        return Err(ExtractError::ExtractionFailed {
            extractor: "soundcloud",
            message: format!("no transcoding streams found for SoundCloud track '{id}'"),
        });
    }

    let primary_ext = formats
        .first()
        .map_or_else(|| "mp3".to_owned(), |f| f.ext.clone());
    let genre = data
        .get("genre")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(|g| vec![g.to_owned()]);
    let top_thumb = thumbnails.first().map(|t| t.url.clone());

    Ok(MediaInfo {
        id,
        extractor: "soundcloud".into(),
        extractor_key: "Soundcloud".into(),
        title: title.clone(),
        track: Some(title),
        artist: uploader.clone(),
        creator: uploader.clone(),
        genres: genre,
        description,
        uploader,
        uploader_id,
        duration,
        view_count,
        like_count,
        thumbnail: top_thumb,
        webpage_url,
        original_url: original_url.to_owned(),
        ext: primary_ext,
        formats,
        thumbnails,
        http_headers: headers.clone(),
        ..Default::default()
    })
}

fn parse_playlist_object(original_url: &str, data: &Value) -> PlaylistInfo {
    let id = data
        .get("id")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "set".to_owned());
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .to_owned();
    let uploader = data
        .pointer("/user/username")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let webpage_url = data
        .get("permalink_url")
        .and_then(Value::as_str)
        .unwrap_or(original_url)
        .to_owned();

    let mut entries = Vec::new();
    if let Some(tracks) = data.get("tracks").and_then(Value::as_array) {
        for tr in tracks {
            let Some(tid) = tr.get("id").and_then(Value::as_u64).map(|n| n.to_string()) else {
                continue;
            };
            let Some(turl) = tr.get("permalink_url").and_then(Value::as_str) else {
                continue;
            };
            let track_title = tr.get("title").and_then(Value::as_str).map(str::to_owned);
            let track_dur = tr
                .get("duration")
                .and_then(Value::as_f64)
                .map(|ms| ms / 1000.0);
            entries.push(PlaylistEntry {
                id: tid,
                title: track_title,
                url: turl.to_owned(),
                duration: track_dur,
                webpage_url: Some(turl.to_owned()),
                uploader: uploader.clone(),
                artist: uploader.clone(),
                album: Some(title.clone()),
                ..Default::default()
            });
        }
    }

    let playlist_count = Some(entries.len());
    PlaylistInfo {
        id,
        extractor: "soundcloud".into(),
        extractor_key: "SoundcloudSet".into(),
        title,
        uploader,
        webpage_url,
        playlist_count,
        entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_parses_soundcloud_track_hydration() {
        let html = r#"
        <html><head></head><body>
        <script>window.__sc_hydration = [
            {"hydratable": "user", "data": {"id": 1}},
            {"hydratable": "sound", "data": {
                "id": 987654321,
                "title": "Synthwave Sunset",
                "description": "Chill track",
                "duration": 185000,
                "playback_count": 12000,
                "likes_count": 450,
                "permalink_url": "https://soundcloud.com/artist/synthwave-sunset",
                "artwork_url": "https://i1.sndcdn.com/artworks-0001-large.jpg",
                "track_authorization": "auth_tok",
                "user": { "username": "ArtistName", "permalink": "artist" },
                "media": {
                    "transcodings": [
                        {
                            "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:987654321/stream/hls",
                            "preset": "mp3_0_1",
                            "format": { "protocol": "hls", "mime_type": "audio/mpeg" }
                        },
                        {
                            "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:987654321/stream/progressive",
                            "preset": "opus_0_0",
                            "format": { "protocol": "progressive", "mime_type": "audio/ogg; codecs=\"opus\"" }
                        }
                    ]
                }
            }}
        ];</script>
        </body></html>"#;

        let hydration = extract_sc_hydration(html).unwrap();
        let res = parse_sc_hydration(
            "https://soundcloud.com/artist/synthwave-sunset",
            &hydration,
            &BTreeMap::new(),
        )
        .unwrap();

        match res {
            ExtractResult::Video(info) => {
                assert_eq!(info.id, "987654321");
                assert_eq!(info.title, "Synthwave Sunset");
                assert_eq!(info.uploader.as_deref(), Some("ArtistName"));
                assert_eq!(info.duration, Some(185.0));
                assert_eq!(info.formats.len(), 2);
                assert_eq!(info.formats[0].ext, "mp3");
                assert_eq!(info.formats[0].protocol, Protocol::Hls);
                assert_eq!(info.formats[1].ext, "opus");
                assert!(info.formats[1].url.contains("track_authorization=auth_tok"));
            }
            ExtractResult::Playlist(_) => panic!("expected Video"),
        }
    }

    #[test]
    fn parses_soundcloud_playlist_hydration() {
        let hydration = serde_json::json!([
            {
                "hydratable": "playlist",
                "data": {
                    "id": 555,
                    "title": "My Set",
                    "permalink_url": "https://soundcloud.com/artist/sets/my-set",
                    "user": { "username": "Curator" },
                    "tracks": [
                        {
                            "id": 11,
                            "title": "Track One",
                            "permalink_url": "https://soundcloud.com/artist/track-one",
                            "duration": 120_000
                        }
                    ]
                }
            }
        ]);
        let res = parse_sc_hydration(
            "https://soundcloud.com/artist/sets/my-set",
            &hydration,
            &BTreeMap::new(),
        )
        .unwrap();
        match res {
            ExtractResult::Playlist(pl) => {
                assert_eq!(pl.title, "My Set");
                assert_eq!(pl.entries.len(), 1);
                assert_eq!(pl.entries[0].duration, Some(120.0));
            }
            ExtractResult::Video(_) => panic!("expected Playlist"),
        }
    }

    #[test]
    fn extracts_client_id_from_js_bundle_and_html_scripts() {
        let html =
            r#"<script crossorigin src="https://a-v2.sndcdn.com/assets/55-8b11a541.js"></script>"#;
        let scripts = extract_asset_script_urls(html);
        assert_eq!(
            scripts,
            vec!["https://a-v2.sndcdn.com/assets/55-8b11a541.js"]
        );

        let js = r#"var foo={client_id:"EIaYzZALUWVfppZ7Y5MXb70vtNM4b2D3"};"#;
        assert_eq!(
            extract_client_id(js).as_deref(),
            Some("EIaYzZALUWVfppZ7Y5MXb70vtNM4b2D3")
        );
    }

    #[test]
    fn skips_encrypted_hls_when_unencrypted_transcoding_exists() {
        let hydration = serde_json::json!([
            {
                "hydratable": "sound",
                "data": {
                    "id": 12345,
                    "title": "Test Track",
                    "media": {
                        "transcodings": [
                            {
                                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:12345/enc/encrypted-hls",
                                "preset": "aac_160k",
                                "format": { "protocol": "encrypted-hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" }
                            },
                            {
                                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:12345/prog/progressive",
                                "preset": "mp3_1_0",
                                "format": { "protocol": "progressive", "mime_type": "audio/mpeg" }
                            }
                        ]
                    }
                }
            }
        ]);
        let res = parse_sc_hydration(
            "https://soundcloud.com/artist/test",
            &hydration,
            &BTreeMap::new(),
        )
        .unwrap();
        match res {
            ExtractResult::Video(info) => {
                assert_eq!(info.formats.len(), 1);
                assert_eq!(info.formats[0].ext, "mp3");
            }
            ExtractResult::Playlist(_) => panic!("expected Video"),
        }
    }

    #[test]
    fn rejects_drm_only_soundcloud_track() {
        let hydration = serde_json::json!([
            {
                "hydratable": "sound",
                "data": {
                    "id": 99999,
                    "title": "DRM Only",
                    "media": {
                        "transcodings": [
                            {
                                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:99999/enc/ctr-encrypted-hls",
                                "preset": "aac_160k",
                                "format": { "protocol": "ctr-encrypted-hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" }
                            }
                        ]
                    }
                }
            }
        ]);
        let err = parse_sc_hydration(
            "https://soundcloud.com/artist/drm-only",
            &hydration,
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert!(matches!(err, ExtractError::Unavailable { .. }));
    }

    #[test]
    fn skips_abr_when_direct_unencrypted_exists_and_sets_aac_96k_bitrate() {
        let hydration = serde_json::json!([
            {
                "hydratable": "sound",
                "data": {
                    "id": 2_164_070_985_u64,
                    "title": "Full Track",
                    "media": {
                        "transcodings": [
                            {
                                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:2164070985/a/stream/hls",
                                "preset": "aac_160k",
                                "format": { "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" }
                            },
                            {
                                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:2164070985/b/stream/hls",
                                "preset": "aac_96k",
                                "format": { "protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\"" }
                            },
                            {
                                "url": "https://api-v2.soundcloud.com/media/soundcloud:tracks:2164070985/c/stream/hls",
                                "preset": "abr_sq",
                                "format": { "protocol": "hls", "mime_type": "audio/mpegurl" }
                            }
                        ]
                    }
                }
            }
        ]);
        let res = parse_sc_hydration(
            "https://soundcloud.com/artist/full-track",
            &hydration,
            &BTreeMap::new(),
        )
        .unwrap();
        let ExtractResult::Video(info) = res else {
            panic!("expected Video");
        };
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].abr, Some(160.0));
        assert_eq!(info.formats[1].abr, Some(96.0));
    }

    #[test]
    fn ranks_full_unencrypted_search_tracks_ahead_of_snipped_and_drm() {
        let items = vec![
            serde_json::json!({
                "id": 1,
                "title": "Preview Only",
                "permalink_url": "https://soundcloud.com/a/preview",
                "policy": "SNIP",
                "duration": 30000,
                "media": {
                    "transcodings": [
                        { "url": "https://api-v2.soundcloud.com/media/1/preview/hls", "snipped": true, "format": { "protocol": "hls" } }
                    ]
                }
            }),
            serde_json::json!({
                "id": 2,
                "title": "DRM Only",
                "permalink_url": "https://soundcloud.com/a/drm",
                "policy": "ALLOW",
                "duration": 180_000,
                "media": {
                    "transcodings": [
                        { "url": "https://api-v2.soundcloud.com/media/2/stream/ctr-encrypted-hls", "snipped": false, "format": { "protocol": "ctr-encrypted-hls" } }
                    ]
                }
            }),
            serde_json::json!({
                "id": 3,
                "title": "Full Playable",
                "permalink_url": "https://soundcloud.com/a/full",
                "policy": "ALLOW",
                "duration": 195_430,
                "media": {
                    "transcodings": [
                        { "url": "https://api-v2.soundcloud.com/media/3/stream/hls", "snipped": false, "format": { "protocol": "hls" } }
                    ]
                }
            }),
        ];
        let top1 = parse_sc_search_entries(&items, 1);
        assert_eq!(top1.len(), 1);
        assert_eq!(top1[0].id, "3");

        let all = parse_sc_search_entries(&items, 3);
        let ids: Vec<&str> = all.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["3", "1", "2"]);
    }
}
