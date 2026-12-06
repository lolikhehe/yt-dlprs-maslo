use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::manifest::dash::parse_dash_mpd;
use ytdlprs_core::manifest::hls::{HlsPlaylist, parse_hls_playlist};
use ytdlprs_core::{Format, MediaInfo, Protocol, Thumbnail};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::traits::{BoxFuture, ExtractOptions, ExtractResult, Extractor, JsChallengeSolver};

#[derive(Debug, Default)]
pub struct GenericExtractor;

impl GenericExtractor {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Extractor for GenericExtractor {
    fn name(&self) -> &'static str {
        "generic"
    }

    fn hosts(&self) -> &'static [&'static str] {
        &[]
    }

    fn matches(&self, url: &Url) -> bool {
        matches!(url.scheme(), "http" | "https")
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
            let url_str = url.as_str();
            let path_str = url.path();

            if has_ext(path_str, &["m3u8", "m3u"]) {
                let text = http
                    .get_text(url_str, &options.extra_headers, cancel)
                    .await?;
                let info = build_hls_mediainfo(url, &text, options)?;
                return Ok(ExtractResult::Video(Box::new(info)));
            }

            if has_ext(path_str, &["mpd"]) {
                let xml = http
                    .get_text(url_str, &options.extra_headers, cancel)
                    .await?;
                let info = build_dash_mediainfo(url, &xml, options)?;
                return Ok(ExtractResult::Video(Box::new(info)));
            }

            // Probe HEAD to detect direct media streams without downloading the whole body
            let mut effective_url: Option<String> = None;
            if let Ok(head) = http.head(url_str, &options.extra_headers, cancel).await {
                if let Some(ct) = &head.content_type {
                    let ct_lower = ct.to_ascii_lowercase();
                    if ct_lower.contains("mpegurl") {
                        let fetch_url = head.final_url.as_str();
                        let text = http
                            .get_text(fetch_url, &options.extra_headers, cancel)
                            .await?;
                        let base = Url::parse(fetch_url).unwrap_or_else(|_| url.clone());
                        let info = build_hls_mediainfo(&base, &text, options)?;
                        return Ok(ExtractResult::Video(Box::new(info)));
                    }
                    if ct_lower.contains("dash+xml") {
                        let fetch_url = head.final_url.as_str();
                        let xml = http
                            .get_text(fetch_url, &options.extra_headers, cancel)
                            .await?;
                        let base = Url::parse(fetch_url).unwrap_or_else(|_| url.clone());
                        let info = build_dash_mediainfo(&base, &xml, options)?;
                        return Ok(ExtractResult::Video(Box::new(info)));
                    }
                    if ct_lower.starts_with("video/")
                        || ct_lower.starts_with("audio/")
                        || (ct_lower.starts_with("application/octet-stream")
                            && guess_media_ext_from_path(path_str).is_some())
                    {
                        let ext = guess_media_ext_from_content_type(&ct_lower)
                            .or_else(|| guess_media_ext_from_path(path_str))
                            .unwrap_or("mp4");
                        let id = derive_id_from_url(url);
                        let is_audio = ct_lower.starts_with("audio/");
                        let format = Format {
                            format_id: "0".into(),
                            ext: ext.to_owned(),
                            url: head.final_url.clone(),
                            protocol: Protocol::Http,
                            filesize: head.content_length,
                            vcodec: if is_audio { Some("none".into()) } else { None },
                            acodec: if is_audio { Some(ext.to_owned()) } else { None },
                            http_headers: options.extra_headers.clone(),
                            ..Default::default()
                        };
                        return Ok(ExtractResult::Video(Box::new(MediaInfo {
                            id: id.clone(),
                            extractor: "generic".into(),
                            extractor_key: "Generic".into(),
                            title: id,
                            webpage_url: url_str.to_owned(),
                            original_url: url_str.to_owned(),
                            ext: ext.to_owned(),
                            formats: vec![format],
                            http_headers: options.extra_headers.clone(),
                            ..Default::default()
                        })));
                    }
                }
                if head.final_url != url_str {
                    effective_url = Some(head.final_url);
                }
            } else if let Some(ext) = guess_media_ext_from_path(path_str) {
                let id = derive_id_from_url(url);
                return Ok(ExtractResult::Video(Box::new(MediaInfo {
                    id: id.clone(),
                    extractor: "generic".into(),
                    extractor_key: "Generic".into(),
                    title: id,
                    webpage_url: url_str.to_owned(),
                    original_url: url_str.to_owned(),
                    ext: ext.to_owned(),
                    formats: vec![Format {
                        format_id: "0".into(),
                        ext: ext.to_owned(),
                        url: url_str.to_owned(),
                        protocol: Protocol::Http,
                        http_headers: options.extra_headers.clone(),
                        ..Default::default()
                    }],
                    http_headers: options.extra_headers.clone(),
                    ..Default::default()
                })));
            }

            // Fallback: fetch HTML and parse OG / JSON-LD / HTML5 video tags / embedded manifests
            let html_fetch_url = effective_url.as_deref().unwrap_or(url_str);
            let html = http
                .get_text(html_fetch_url, &options.extra_headers, cancel)
                .await?;
            let base_url = effective_url.as_deref().and_then(|u| Url::parse(u).ok());
            let info = parse_html_media(
                base_url.as_ref().unwrap_or(url),
                &html,
                &options.extra_headers,
            )?;
            Ok(ExtractResult::Video(Box::new(info)))
        })
    }
}

fn build_hls_mediainfo(
    url: &Url,
    content: &str,
    options: &ExtractOptions,
) -> Result<MediaInfo, ExtractError> {
    let parsed = parse_hls_playlist(content, url.as_str())?;
    let id = derive_id_from_url(url);
    let mut formats = Vec::new();
    let mut is_live = false;

    match parsed {
        HlsPlaylist::Master(master) => {
            for (idx, v) in master.variants.into_iter().enumerate() {
                formats.push(Format {
                    format_id: format!("hls-{idx}"),
                    format_note: v.name.clone(),
                    ext: "mp4".into(),
                    url: v.uri.clone(),
                    protocol: Protocol::Hls,
                    width: v.width,
                    height: v.height,
                    fps: v.fps,
                    vcodec: v.codecs.clone(),
                    tbr: v.bandwidth.map(|b| b as f64 / 1000.0),
                    manifest_url: Some(url.to_string()),
                    http_headers: options.extra_headers.clone(),
                    hls_variant: Some(Box::new(v)),
                    ..Default::default()
                });
            }
        }
        HlsPlaylist::Media(media) => {
            is_live = !media.is_endlist;
            formats.push(Format {
                format_id: "hls-0".into(),
                ext: "mp4".into(),
                url: url.to_string(),
                protocol: Protocol::Hls,
                manifest_url: Some(url.to_string()),
                http_headers: options.extra_headers.clone(),
                ..Default::default()
            });
        }
    }

    Ok(MediaInfo {
        id: id.clone(),
        extractor: "generic".into(),
        extractor_key: "Generic".into(),
        title: id,
        webpage_url: url.to_string(),
        original_url: url.to_string(),
        is_live,
        ext: "mp4".into(),
        formats,
        http_headers: options.extra_headers.clone(),
        ..Default::default()
    })
}

fn build_dash_mediainfo(
    url: &Url,
    xml: &str,
    options: &ExtractOptions,
) -> Result<MediaInfo, ExtractError> {
    let mpd = parse_dash_mpd(xml, url.as_str())?;
    let id = derive_id_from_url(url);
    let mut formats = Vec::new();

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
        formats.push(Format {
            format_id: format!("dash-{}", rep.id),
            ext: ext.into(),
            url: url.to_string(),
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
            manifest_url: Some(url.to_string()),
            http_headers: options.extra_headers.clone(),
            dash_representation: Some(Box::new(rep)),
            ..Default::default()
        });
    }

    Ok(MediaInfo {
        id: id.clone(),
        extractor: "generic".into(),
        extractor_key: "Generic".into(),
        title: id,
        duration: mpd.duration_seconds,
        webpage_url: url.to_string(),
        original_url: url.to_string(),
        is_live: mpd.is_live,
        ext: "mp4".into(),
        formats,
        http_headers: options.extra_headers.clone(),
        ..Default::default()
    })
}

pub fn parse_html_media(
    base_url: &Url,
    html: &str,
    extra_headers: &BTreeMap<String, String>,
) -> Result<MediaInfo, ExtractError> {
    static TITLE_RE: OnceLock<Regex> = OnceLock::new();
    static META_RE: OnceLock<Regex> = OnceLock::new();
    static VIDEO_SRC_RE: OnceLock<Regex> = OnceLock::new();
    static JSONLD_RE: OnceLock<Regex> = OnceLock::new();
    static MANIFEST_RE: OnceLock<Regex> = OnceLock::new();

    let title_re =
        TITLE_RE.get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").expect("regex"));
    let meta_re = META_RE.get_or_init(|| Regex::new(r"(?is)<meta\s+([^>]+?)>").expect("regex"));
    let video_src_re = VIDEO_SRC_RE.get_or_init(|| {
        Regex::new(r#"(?is)<(?:video|source)[^>]+src=["']([^"']+)["']"#).expect("regex")
    });
    let jsonld_re = JSONLD_RE.get_or_init(|| {
        Regex::new(r#"(?is)<script[^>]+type=["']application/ld\+json["'][^>]*>(.*?)</script>"#)
            .expect("regex")
    });
    let manifest_re = MANIFEST_RE.get_or_init(|| {
        Regex::new(r#"https?://[^\s"'<>\\]+\.(?:m3u8|mpd)(?:\?[^\s"'<>\\]*)?"#).expect("regex")
    });

    let mut title: Option<String> = None;
    let mut description: Option<String> = None;
    let mut thumbnails = Vec::new();
    let mut formats = Vec::new();
    let mut seen_urls = std::collections::HashSet::new();

    for cap in meta_re.captures_iter(html) {
        let attrs = &cap[1];
        let prop =
            extract_html_attr(attrs, "property").or_else(|| extract_html_attr(attrs, "name"));
        let content = extract_html_attr(attrs, "content");
        if let (Some(p), Some(c)) = (prop, content) {
            if p.eq_ignore_ascii_case("og:title") {
                if title.is_none() {
                    title = Some(html_unescape(c));
                }
            } else if p.eq_ignore_ascii_case("og:description")
                || p.eq_ignore_ascii_case("description")
            {
                if description.is_none() {
                    description = Some(html_unescape(c));
                }
            } else if p.eq_ignore_ascii_case("og:image") {
                if let Ok(resolved) = base_url.join(c) {
                    thumbnails.push(Thumbnail {
                        url: resolved.to_string(),
                        ..Default::default()
                    });
                }
            } else if (p.eq_ignore_ascii_case("og:video")
                || p.eq_ignore_ascii_case("og:video:url")
                || p.eq_ignore_ascii_case("og:video:secure_url"))
                && let Ok(resolved) = base_url.join(c)
            {
                let u = resolved.to_string();
                if seen_urls.insert(u.clone()) {
                    formats.push(format_from_url(&u, formats.len(), extra_headers));
                }
            }
        }
    }

    if title.is_none()
        && let Some(cap) = title_re.captures(html)
    {
        let t = html_unescape(cap[1].trim());
        if !t.is_empty() {
            title = Some(t);
        }
    }

    for cap in jsonld_re.captures_iter(html) {
        if let Ok(val) = serde_json::from_str::<Value>(cap[1].trim()) {
            collect_jsonld_video(
                &val,
                base_url,
                &mut title,
                &mut description,
                &mut formats,
                &mut seen_urls,
                extra_headers,
            );
        }
    }

    for cap in video_src_re.captures_iter(html) {
        if let Ok(resolved) = base_url.join(&cap[1]) {
            let u = resolved.to_string();
            if seen_urls.insert(u.clone()) {
                formats.push(format_from_url(&u, formats.len(), extra_headers));
            }
        }
    }

    for mat in manifest_re.find_iter(html) {
        let u = mat.as_str().to_owned();
        if seen_urls.insert(u.clone()) {
            formats.push(format_from_url(&u, formats.len(), extra_headers));
        }
    }

    if formats.is_empty() {
        return Err(ExtractError::ExtractionFailed {
            extractor: "generic",
            message: format!("no playable media URLs found on '{base_url}'"),
        });
    }

    let id = derive_id_from_url(base_url);
    let primary_ext = formats
        .first()
        .map_or_else(|| "mp4".to_owned(), |f| f.ext.clone());

    Ok(MediaInfo {
        id: id.clone(),
        extractor: "generic".into(),
        extractor_key: "Generic".into(),
        title: title.unwrap_or(id),
        description,
        webpage_url: base_url.to_string(),
        original_url: base_url.to_string(),
        ext: primary_ext,
        formats,
        thumbnails,
        http_headers: extra_headers.clone(),
        ..Default::default()
    })
}

fn collect_jsonld_video(
    val: &Value,
    base_url: &Url,
    title: &mut Option<String>,
    description: &mut Option<String>,
    formats: &mut Vec<Format>,
    seen_urls: &mut std::collections::HashSet<String>,
    extra_headers: &BTreeMap<String, String>,
) {
    match val {
        Value::Array(items) => {
            for item in items {
                collect_jsonld_video(
                    item,
                    base_url,
                    title,
                    description,
                    formats,
                    seen_urls,
                    extra_headers,
                );
            }
        }
        Value::Object(map) => {
            let is_video = map
                .get("@type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("VideoObject"));
            if is_video {
                if title.is_none()
                    && let Some(n) = map.get("name").and_then(Value::as_str)
                {
                    *title = Some(n.to_owned());
                }
                if description.is_none()
                    && let Some(d) = map.get("description").and_then(Value::as_str)
                {
                    *description = Some(d.to_owned());
                }
                if let Some(cu) = map.get("contentUrl").and_then(Value::as_str)
                    && let Ok(resolved) = base_url.join(cu)
                {
                    let u = resolved.to_string();
                    if seen_urls.insert(u.clone()) {
                        formats.push(format_from_url(&u, formats.len(), extra_headers));
                    }
                }
            }
        }
        _ => {}
    }
}

fn format_from_url(url: &str, idx: usize, headers: &BTreeMap<String, String>) -> Format {
    let path_part = url.split('?').next().unwrap_or(url);
    let protocol = if has_ext(path_part, &["m3u8", "m3u"]) {
        Protocol::Hls
    } else if has_ext(path_part, &["mpd"]) {
        Protocol::Dash
    } else {
        Protocol::Http
    };
    let ext = guess_media_ext_from_path(path_part)
        .unwrap_or("mp4")
        .to_owned();
    Format {
        format_id: format!("generic-{idx}"),
        ext,
        url: url.to_owned(),
        protocol,
        http_headers: headers.clone(),
        ..Default::default()
    }
}

fn extract_html_attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let name_bytes = name.as_bytes();
    let nlen = name_bytes.len();
    if bytes.len() <= nlen {
        return None;
    }

    let mut i = 0_usize;
    while i + nlen < bytes.len() {
        if bytes[i..i + nlen].eq_ignore_ascii_case(name_bytes)
            && bytes[i + nlen] == b'='
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
        {
            let after = attrs[i + nlen + 1..].trim_start();
            let first = *after.as_bytes().first()?;
            if first == b'"' || first == b'\'' {
                let rest = &after[1..];
                let end = rest.find(first as char)?;
                return Some(&rest[..end]);
            }
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            return Some(&after[..end]);
        }
        i += 1;
    }
    None
}

fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(after) = rest.strip_prefix("&amp;") {
            out.push('&');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&quot;") {
            out.push('"');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&#39;") {
            out.push('\'');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&lt;") {
            out.push('<');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("&gt;") {
            out.push('>');
            rest = after;
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn derive_id_from_url(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut s| s.rfind(|seg| !seg.is_empty()))
        .map(|seg| seg.split('.').next().unwrap_or(seg))
        .filter(|s| !s.is_empty())
        .unwrap_or("media")
        .to_owned()
}

fn has_ext(path: &str, candidates: &[&str]) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| candidates.iter().any(|c| ext.eq_ignore_ascii_case(c)))
}

fn guess_media_ext_from_path(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => Some("mp4"),
        "webm" => Some("webm"),
        "mkv" => Some("mkv"),
        "m4a" => Some("m4a"),
        "mp3" => Some("mp3"),
        "opus" => Some("opus"),
        "ogg" => Some("ogg"),
        "wav" => Some("wav"),
        "flac" => Some("flac"),
        _ => None,
    }
}

fn guess_media_ext_from_content_type(ct: &str) -> Option<&'static str> {
    if ct.contains("mp4") {
        if ct.starts_with("audio/") {
            Some("m4a")
        } else {
            Some("mp4")
        }
    } else if ct.contains("webm") {
        Some("webm")
    } else if ct.contains("matroska") {
        Some("mkv")
    } else if ct.contains("mpeg") {
        Some("mp3")
    } else if ct.contains("ogg") {
        Some("ogg")
    } else if ct.contains("flac") {
        Some("flac")
    } else if ct.contains("wav") {
        Some("wav")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_html_opengraph_and_jsonld() {
        let html = r#"<!doctype html>
<html>
<head>
  <title>Fallback Title</title>
  <meta property="og:title" content="Awesome &amp; Clip">
  <meta property="og:image" content="/thumb.jpg">
  <script type="application/ld+json">
  {
    "@context": "https://schema.org",
    "@type": "VideoObject",
    "name": "JSONLD Name",
    "contentUrl": "/media/clip.mp4"
  }
  </script>
</head>
<body>
  <video src="/media/alt.webm"></video>
</body>
</html>"#;
        let url = Url::parse("https://example.com/watch/42").unwrap();
        let info = parse_html_media(&url, html, &BTreeMap::new()).unwrap();
        assert_eq!(info.title, "Awesome & Clip");
        assert_eq!(info.thumbnails[0].url, "https://example.com/thumb.jpg");
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].url, "https://example.com/media/clip.mp4");
        assert_eq!(info.formats[1].url, "https://example.com/media/alt.webm");
    }
}
