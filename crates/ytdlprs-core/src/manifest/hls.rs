use std::sync::Arc;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::CoreError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HlsKeyMethod {
    None,
    Aes128,
    SampleAes,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HlsKey {
    pub method: HlsKeyMethod,
    pub uri: Option<String>,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HlsByteRange {
    pub length: u64,
    pub offset: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsSegment {
    pub uri: String,
    pub duration: f64,
    pub sequence: u64,
    pub title: Option<String>,
    pub byte_range: Option<HlsByteRange>,
    pub key: Option<Arc<HlsKey>>,
    pub map_uri: Option<Arc<str>>,
    pub map_byte_range: Option<HlsByteRange>,
    pub discontinuity: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HlsVariant {
    pub uri: String,
    pub bandwidth: Option<u64>,
    pub average_bandwidth: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub codecs: Option<String>,
    pub audio_group: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HlsMediaTrack {
    pub media_type: String,
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub uri: Option<String>,
    pub default: bool,
    pub autoselect: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsMasterPlaylist {
    pub variants: Vec<HlsVariant>,
    pub media_tracks: Vec<HlsMediaTrack>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsMediaPlaylist {
    pub target_duration: f64,
    pub media_sequence: u64,
    pub is_endlist: bool,
    pub segments: Vec<HlsSegment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HlsPlaylist {
    Master(HlsMasterPlaylist),
    Media(HlsMediaPlaylist),
}

pub fn parse_hls_playlist(content: &str, base_url: &str) -> Result<HlsPlaylist, CoreError> {
    let base = Url::parse(base_url)
        .map_err(|e| CoreError::ManifestParse(format!("invalid HLS base URL '{base_url}': {e}")))?;

    let is_master = content.contains("#EXT-X-STREAM-INF");

    if is_master {
        parse_master(content, &base).map(HlsPlaylist::Master)
    } else {
        parse_media(content, &base).map(HlsPlaylist::Media)
    }
}

fn parse_master(content: &str, base: &Url) -> Result<HlsMasterPlaylist, CoreError> {
    let mut variants = Vec::new();
    let mut media_tracks = Vec::new();
    let mut pending_stream_inf: Option<HlsVariant> = None;
    let base_prefix = url_dir_prefix(base);

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let mut media_type = String::new();
            let mut group_id = String::new();
            let mut name = String::new();
            let mut language = None;
            let mut uri_raw: Option<&str> = None;
            let mut default = false;
            let mut autoselect = false;
            for_each_attr(rest, |k, v| {
                if k.eq_ignore_ascii_case("TYPE") {
                    v.clone_into(&mut media_type);
                } else if k.eq_ignore_ascii_case("GROUP-ID") {
                    v.clone_into(&mut group_id);
                } else if k.eq_ignore_ascii_case("NAME") {
                    v.clone_into(&mut name);
                } else if k.eq_ignore_ascii_case("LANGUAGE") {
                    language = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("URI") {
                    uri_raw = Some(v);
                } else if k.eq_ignore_ascii_case("DEFAULT") {
                    default = v.eq_ignore_ascii_case("YES");
                } else if k.eq_ignore_ascii_case("AUTOSELECT") {
                    autoselect = v.eq_ignore_ascii_case("YES");
                }
            });
            let uri = uri_raw
                .map(|u| resolve_url(base, base_prefix, u))
                .transpose()?;
            media_tracks.push(HlsMediaTrack {
                media_type,
                group_id,
                name,
                language,
                uri,
                default,
                autoselect,
            });
        } else if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let mut variant = HlsVariant::default();
            for_each_attr(rest, |k, v| {
                if k.eq_ignore_ascii_case("BANDWIDTH") {
                    variant.bandwidth = v.parse().ok();
                } else if k.eq_ignore_ascii_case("AVERAGE-BANDWIDTH") {
                    variant.average_bandwidth = v.parse().ok();
                } else if k.eq_ignore_ascii_case("RESOLUTION") {
                    if let Some((w, h)) = parse_resolution(v) {
                        variant.width = Some(w);
                        variant.height = Some(h);
                    }
                } else if k.eq_ignore_ascii_case("FRAME-RATE") {
                    variant.fps = v.parse().ok();
                } else if k.eq_ignore_ascii_case("CODECS") {
                    variant.codecs = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("AUDIO") {
                    variant.audio_group = Some(v.to_owned());
                } else if k.eq_ignore_ascii_case("NAME") {
                    variant.name = Some(v.to_owned());
                }
            });
            pending_stream_inf = Some(variant);
        } else if !line.starts_with('#')
            && let Some(mut variant) = pending_stream_inf.take()
        {
            variant.uri = resolve_url(base, base_prefix, line)?;
            variants.push(variant);
        }
    }

    Ok(HlsMasterPlaylist {
        variants,
        media_tracks,
    })
}

fn parse_media(content: &str, base: &Url) -> Result<HlsMediaPlaylist, CoreError> {
    let mut target_duration = 0.0_f64;
    let mut media_sequence = 0_u64;
    let mut is_endlist = false;
    let mut segments = Vec::new();
    let base_prefix = url_dir_prefix(base);

    let mut current_key: Option<Arc<HlsKey>> = None;
    let mut current_map_uri: Option<Arc<str>> = None;
    let mut current_map_byte_range: Option<HlsByteRange> = None;
    let mut pending_duration: Option<f64> = None;
    let mut pending_title: Option<String> = None;
    let mut pending_byte_range: Option<HlsByteRange> = None;
    let mut last_byte_end: u64 = 0;
    let mut discontinuity = false;
    let mut seq_offset: u64 = 0;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_duration = rest.trim().parse().unwrap_or(0.0);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = rest.trim().parse().unwrap_or(0);
        } else if line == "#EXT-X-ENDLIST" {
            is_endlist = true;
        } else if line == "#EXT-X-DISCONTINUITY" {
            discontinuity = true;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let mut method_raw: Option<&str> = None;
            let mut uri_raw: Option<&str> = None;
            let mut iv_raw: Option<&str> = None;
            for_each_attr(rest, |k, v| {
                if k.eq_ignore_ascii_case("METHOD") {
                    method_raw = Some(v);
                } else if k.eq_ignore_ascii_case("URI") {
                    uri_raw = Some(v);
                } else if k.eq_ignore_ascii_case("IV") {
                    iv_raw = Some(v);
                }
            });
            let method = match method_raw {
                None => HlsKeyMethod::None,
                Some(m) if m.eq_ignore_ascii_case("NONE") => HlsKeyMethod::None,
                Some(m) if m.eq_ignore_ascii_case("AES-128") => HlsKeyMethod::Aes128,
                Some(m) if m.eq_ignore_ascii_case("SAMPLE-AES") => HlsKeyMethod::SampleAes,
                Some(other) => HlsKeyMethod::Other(other.to_ascii_uppercase()),
            };
            if method == HlsKeyMethod::None {
                current_key = None;
            } else {
                let uri = uri_raw
                    .map(|u| resolve_url(base, base_prefix, u))
                    .transpose()?;
                let iv = iv_raw.and_then(parse_iv_hex);
                current_key = Some(Arc::new(HlsKey { method, uri, iv }));
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let mut uri_raw: Option<&str> = None;
            let mut br_raw: Option<&str> = None;
            for_each_attr(rest, |k, v| {
                if k.eq_ignore_ascii_case("URI") {
                    uri_raw = Some(v);
                } else if k.eq_ignore_ascii_case("BYTERANGE") {
                    br_raw = Some(v);
                }
            });
            current_map_uri = uri_raw
                .map(|u| resolve_url(base, base_prefix, u).map(Arc::<str>::from))
                .transpose()?;
            current_map_byte_range = br_raw.and_then(|br| parse_byte_range(br, 0));
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            if let Some(br) = parse_byte_range(rest.trim(), last_byte_end) {
                last_byte_end = br.offset + br.length;
                pending_byte_range = Some(br);
            }
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let mut parts = rest.splitn(2, ',');
            pending_duration = parts.next().and_then(|d| d.trim().parse::<f64>().ok());
            pending_title = parts
                .next()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
        } else if !line.starts_with('#') {
            let uri = resolve_url(base, base_prefix, line)?;
            let seq = media_sequence + seq_offset;
            seq_offset += 1;
            segments.push(HlsSegment {
                uri,
                duration: pending_duration.take().unwrap_or(0.0),
                sequence: seq,
                title: pending_title.take(),
                byte_range: pending_byte_range.take(),
                key: current_key.clone(),
                map_uri: current_map_uri.clone(),
                map_byte_range: current_map_byte_range.clone(),
                discontinuity,
            });
            discontinuity = false;
        }
    }

    Ok(HlsMediaPlaylist {
        target_duration,
        media_sequence,
        is_endlist,
        segments,
    })
}

pub(crate) fn url_dir_prefix(base: &Url) -> Option<&str> {
    if !matches!(base.scheme(), "http" | "https") {
        return None;
    }
    let s = base.as_str();
    let without_qf = s.split(['?', '#']).next()?;
    let scheme_end = without_qf.find("://")?;
    let after_scheme = &without_qf[scheme_end + 3..];
    let last_slash = after_scheme.rfind('/')?;
    Some(&without_qf[..=scheme_end + 3 + last_slash])
}

pub(crate) fn is_simple_relative_uri(relative: &str) -> bool {
    if relative.is_empty() || relative.starts_with(['/', '?', '#', '.']) {
        return false;
    }
    let path_part = relative.split(['?', '#']).next().unwrap_or(relative);
    if path_part.contains(':') || path_part.contains("/.") {
        return false;
    }
    relative.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_'
                    | b'.'
                    | b'~'
                    | b'/'
                    | b'?'
                    | b'&'
                    | b'='
                    | b'%'
                    | b'+'
                    | b','
                    | b';'
                    | b'$'
                    | b'!'
                    | b'*'
                    | b'\''
                    | b'('
                    | b')'
                    | b'@'
                    | b':'
            )
    })
}

fn resolve_url(base: &Url, base_prefix: Option<&str>, relative: &str) -> Result<String, CoreError> {
    if let Some(prefix) = base_prefix
        && is_simple_relative_uri(relative)
    {
        let mut out = String::with_capacity(prefix.len() + relative.len());
        out.push_str(prefix);
        out.push_str(relative);
        return Ok(out);
    }
    base.join(relative).map(Into::into).map_err(|e| {
        CoreError::ManifestParse(format!("failed to resolve HLS URL '{relative}': {e}"))
    })
}

fn parse_resolution(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x').or_else(|| s.split_once('X'))?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

fn parse_byte_range(s: &str, default_offset: u64) -> Option<HlsByteRange> {
    if let Some((len_s, off_s)) = s.split_once('@') {
        Some(HlsByteRange {
            length: len_s.trim().parse().ok()?,
            offset: off_s.trim().parse().ok()?,
        })
    } else {
        Some(HlsByteRange {
            length: s.trim().parse().ok()?,
            offset: default_offset,
        })
    }
}

fn parse_iv_hex(s: &str) -> Option<[u8; 16]> {
    let trimmed = s.trim();
    let hex_str = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex_str.len() > 32 || hex_str.is_empty() || !hex_str.is_ascii() {
        return None;
    }
    let mut padded = [b'0'; 32];
    padded[32 - hex_str.len()..].copy_from_slice(hex_str.as_bytes());
    let mut out = [0_u8; 16];
    let (chunks, _) = padded.as_chunks::<2>();
    for (i, chunk) in chunks.iter().enumerate() {
        let pair = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

fn for_each_attr<'a>(input: &'a str, mut on_attr: impl FnMut(&'a str, &'a str)) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        while i < len && (bytes[i] == b' ' || bytes[i] == b',') {
            i += 1;
        }
        let key_start = i;
        while i < len && bytes[i] != b'=' {
            i += 1;
        }
        if i >= len {
            break;
        }
        let key = input[key_start..i].trim();
        i += 1; // skip '='

        let val = if i < len && bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != b'"' {
                i += 1;
            }
            let v = &input[val_start..i];
            if i < len {
                i += 1;
            }
            v
        } else {
            let val_start = i;
            while i < len && bytes[i] != b',' {
                i += 1;
            }
            input[val_start..i].trim()
        };

        if !key.is_empty() {
            on_attr(key, val);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_master_playlist() {
        let m3u8 = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="audio/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=2800000,AVERAGE-BANDWIDTH=2500000,RESOLUTION=1920x1080,FRAME-RATE=60.0,CODECS="avc1.64002a,mp4a.40.2",AUDIO="audio"
1080p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS="avc1.4d401e"
https://cdn.example.com/360p.m3u8
"#;
        let parsed = parse_hls_playlist(m3u8, "https://example.com/hls/master.m3u8").unwrap();
        match parsed {
            HlsPlaylist::Master(master) => {
                assert_eq!(master.variants.len(), 2);
                assert_eq!(
                    master.variants[0].uri,
                    "https://example.com/hls/1080p/index.m3u8"
                );
                assert_eq!(master.variants[0].width, Some(1920));
                assert_eq!(master.variants[0].height, Some(1080));
                assert_eq!(master.variants[0].fps, Some(60.0));
                assert_eq!(master.variants[1].uri, "https://cdn.example.com/360p.m3u8");
                assert_eq!(master.media_tracks.len(), 1);
                assert_eq!(
                    master.media_tracks[0].uri.as_deref(),
                    Some("https://example.com/hls/audio/en.m3u8")
                );
            }
            HlsPlaylist::Media(_) => panic!("expected master playlist"),
        }
    }

    #[test]
    fn parses_encrypted_media_playlist() {
        let m3u8 = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-MAP:URI="init.mp4",BYTERANGE="720@0"
#EXT-X-KEY:METHOD=AES-128,URI="keys/key.bin",IV=0x0000000000000000000000000000000A
#EXTINF:6.000,First segment
#EXT-X-BYTERANGE:1000@720
seg1.m4s
#EXTINF:5.500,
#EXT-X-BYTERANGE:1200
seg1.m4s
#EXT-X-ENDLIST
"#;
        let parsed = parse_hls_playlist(m3u8, "https://example.com/vod/media.m3u8").unwrap();
        match parsed {
            HlsPlaylist::Media(media) => {
                assert!(media.is_endlist);
                assert_eq!(media.media_sequence, 10);
                assert_eq!(media.segments.len(), 2);
                let s0 = &media.segments[0];
                assert_eq!(s0.sequence, 10);
                assert_eq!(s0.uri, "https://example.com/vod/seg1.m4s");
                assert_eq!(
                    s0.map_uri.as_deref(),
                    Some("https://example.com/vod/init.mp4")
                );
                assert_eq!(
                    s0.map_byte_range,
                    Some(HlsByteRange {
                        length: 720,
                        offset: 0
                    })
                );
                assert_eq!(
                    s0.byte_range,
                    Some(HlsByteRange {
                        length: 1000,
                        offset: 720
                    })
                );
                let key = s0.key.as_ref().unwrap();
                assert_eq!(key.method, HlsKeyMethod::Aes128);
                assert_eq!(
                    key.uri.as_deref(),
                    Some("https://example.com/vod/keys/key.bin")
                );
                assert_eq!(key.iv.unwrap()[15], 0x0A);

                let s1 = &media.segments[1];
                assert_eq!(s1.sequence, 11);
                assert_eq!(
                    s1.byte_range,
                    Some(HlsByteRange {
                        length: 1200,
                        offset: 1720
                    })
                );
            }
            HlsPlaylist::Master(_) => panic!("expected media playlist"),
        }
    }
}
