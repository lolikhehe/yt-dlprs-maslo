use std::cmp::Ordering;

use crate::error::CoreError;
use crate::model::{Format, Protocol};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortField {
    pub name: String,
    pub ascending: bool,
    pub target: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FormatSortSpec {
    pub fields: Vec<SortField>,
}

impl FormatSortSpec {
    pub fn parse(spec: &str) -> Result<Self, CoreError> {
        let mut fields = Vec::new();
        for raw in spec.split(',') {
            let token = raw.trim();
            if token.is_empty() {
                continue;
            }
            let (ascending, rest) = if let Some(r) = token.strip_prefix('+') {
                (true, r)
            } else if let Some(r) = token.strip_prefix('-') {
                (false, r)
            } else {
                (false, token)
            };

            let (name, target) = if let Some((k, v)) = rest.split_once(':') {
                (k.trim().to_ascii_lowercase(), Some(v.trim().to_owned()))
            } else {
                (rest.trim().to_ascii_lowercase(), None)
            };

            if name.is_empty() {
                return Err(CoreError::InvalidFormatSort(token.to_owned()));
            }
            fields.push(SortField {
                name,
                ascending,
                target,
            });
        }
        Ok(Self { fields })
    }
}

pub fn sort_formats(formats: &mut [Format], spec: Option<&FormatSortSpec>) {
    formats.sort_by(|a, b| compare_formats(a, b, spec));
}

#[must_use]
pub fn compare_formats(a: &Format, b: &Format, spec: Option<&FormatSortSpec>) -> Ordering {
    if let Some(s) = spec {
        for field in &s.fields {
            let ord = compare_by_field(a, b, field);
            if ord != Ordering::Equal {
                return if field.ascending { ord.reverse() } else { ord };
            }
        }
    }

    // Default yt-dlp descending quality order (best first)
    compare_default_desc(a, b)
}

fn compare_default_desc(a: &Format, b: &Format) -> Ordering {
    b.has_video()
        .cmp(&a.has_video())
        .then_with(|| b.preference.unwrap_or(0).cmp(&a.preference.unwrap_or(0)))
        .then_with(|| cmp_opt_f64_desc(a.quality, b.quality))
        .then_with(|| {
            b.min_dimension()
                .unwrap_or(0)
                .cmp(&a.min_dimension().unwrap_or(0))
        })
        .then_with(|| cmp_opt_f64_desc(a.fps, b.fps))
        .then_with(|| vcodec_rank(b.vcodec.as_deref()).cmp(&vcodec_rank(a.vcodec.as_deref())))
        .then_with(|| cmp_opt_f64_desc(a.effective_tbr(), b.effective_tbr()))
        .then_with(|| {
            b.effective_filesize()
                .unwrap_or(0)
                .cmp(&a.effective_filesize().unwrap_or(0))
        })
        .then_with(|| acodec_rank(b.acodec.as_deref()).cmp(&acodec_rank(a.acodec.as_deref())))
        .then_with(|| ext_rank(&b.ext).cmp(&ext_rank(&a.ext)))
        .then_with(|| protocol_rank(&b.protocol).cmp(&protocol_rank(&a.protocol)))
        .then_with(|| a.format_id.cmp(&b.format_id))
}

fn compare_by_field(a: &Format, b: &Format, field: &SortField) -> Ordering {
    match field.name.as_str() {
        "res" | "resolution" => {
            if let Some(target_str) = &field.target
                && let Ok(target) = target_str.parse::<u32>()
            {
                let a_fit = a.min_dimension().is_some_and(|d| d <= target);
                let b_fit = b.min_dimension().is_some_and(|d| d <= target);
                let fit_ord = b_fit.cmp(&a_fit);
                if fit_ord != Ordering::Equal {
                    return fit_ord;
                }
            }
            b.min_dimension()
                .unwrap_or(0)
                .cmp(&a.min_dimension().unwrap_or(0))
        }
        "fps" => cmp_opt_f64_desc(a.fps, b.fps),
        "tbr" | "br" | "bitrate" => cmp_opt_f64_desc(a.effective_tbr(), b.effective_tbr()),
        "vbr" => cmp_opt_f64_desc(a.vbr, b.vbr),
        "abr" => cmp_opt_f64_desc(a.abr, b.abr),
        "asr" => b.asr.unwrap_or(0).cmp(&a.asr.unwrap_or(0)),
        "size" | "filesize" => b
            .effective_filesize()
            .unwrap_or(0)
            .cmp(&a.effective_filesize().unwrap_or(0)),
        "ext" => {
            if let Some(target) = &field.target {
                let ra = preferred_index(a.ext.as_str(), target);
                let rb = preferred_index(b.ext.as_str(), target);
                ra.cmp(&rb)
            } else {
                ext_rank(&b.ext).cmp(&ext_rank(&a.ext))
            }
        }
        "vcodec" => {
            if let Some(target) = &field.target {
                let ra = preferred_prefix_index(a.vcodec.as_deref().unwrap_or(""), target);
                let rb = preferred_prefix_index(b.vcodec.as_deref().unwrap_or(""), target);
                ra.cmp(&rb)
            } else {
                vcodec_rank(b.vcodec.as_deref()).cmp(&vcodec_rank(a.vcodec.as_deref()))
            }
        }
        "acodec" => {
            if let Some(target) = &field.target {
                let ra = preferred_prefix_index(a.acodec.as_deref().unwrap_or(""), target);
                let rb = preferred_prefix_index(b.acodec.as_deref().unwrap_or(""), target);
                ra.cmp(&rb)
            } else {
                acodec_rank(b.acodec.as_deref()).cmp(&acodec_rank(a.acodec.as_deref()))
            }
        }
        "proto" | "protocol" => protocol_rank(&b.protocol).cmp(&protocol_rank(&a.protocol)),
        "quality" => cmp_opt_f64_desc(a.quality, b.quality),
        "hasvid" => b.has_video().cmp(&a.has_video()),
        "hasaud" => b.has_audio().cmp(&a.has_audio()),
        _ => Ordering::Equal,
    }
}

#[inline]
fn starts_with_ignore_ascii_case(val: &str, prefix: &str) -> bool {
    val.len() >= prefix.len()
        && val.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn preferred_index(val: &str, target: &str) -> usize {
    target
        .split(':')
        .position(|p| val.eq_ignore_ascii_case(p))
        .unwrap_or(usize::MAX)
}

fn preferred_prefix_index(val: &str, target: &str) -> usize {
    target
        .split(':')
        .position(|p| starts_with_ignore_ascii_case(val, p))
        .unwrap_or(usize::MAX)
}

fn cmp_opt_f64_desc(a: Option<f64>, b: Option<f64>) -> Ordering {
    match (a, b) {
        (Some(av), Some(bv)) => bv.partial_cmp(&av).unwrap_or(Ordering::Equal),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[must_use]
pub fn vcodec_rank(codec: Option<&str>) -> u8 {
    let Some(c) = codec else {
        return 0;
    };
    if c.eq_ignore_ascii_case("none") {
        return 0;
    }
    if starts_with_ignore_ascii_case(c, "av01") || starts_with_ignore_ascii_case(c, "av1") {
        50
    } else if starts_with_ignore_ascii_case(c, "vp9") || starts_with_ignore_ascii_case(c, "vp09") {
        40
    } else if starts_with_ignore_ascii_case(c, "hev1")
        || starts_with_ignore_ascii_case(c, "hvc1")
        || starts_with_ignore_ascii_case(c, "h265")
        || starts_with_ignore_ascii_case(c, "hevc")
    {
        35
    } else if starts_with_ignore_ascii_case(c, "avc1") || starts_with_ignore_ascii_case(c, "h264") {
        30
    } else if starts_with_ignore_ascii_case(c, "vp8") {
        20
    } else {
        10
    }
}

#[must_use]
pub fn acodec_rank(codec: Option<&str>) -> u8 {
    let Some(c) = codec else {
        return 0;
    };
    if c.eq_ignore_ascii_case("none") {
        return 0;
    }
    if starts_with_ignore_ascii_case(c, "opus") {
        50
    } else if starts_with_ignore_ascii_case(c, "mp4a") || starts_with_ignore_ascii_case(c, "aac") {
        40
    } else if starts_with_ignore_ascii_case(c, "vorbis") {
        30
    } else if starts_with_ignore_ascii_case(c, "mp3") {
        20
    } else {
        10
    }
}

#[must_use]
pub fn ext_rank(ext: &str) -> u8 {
    if ext.eq_ignore_ascii_case("mp4") || ext.eq_ignore_ascii_case("m4a") {
        40
    } else if ext.eq_ignore_ascii_case("webm") {
        30
    } else if ext.eq_ignore_ascii_case("mkv") {
        20
    } else {
        10
    }
}

#[must_use]
pub fn protocol_rank(proto: &Protocol) -> u8 {
    match proto {
        Protocol::Http => 30,
        Protocol::Dash => 20,
        Protocol::Hls => 15,
        Protocol::Unknown(_) => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_format(
        id: &str,
        height: Option<u32>,
        vcodec: Option<&str>,
        acodec: Option<&str>,
        tbr: f64,
    ) -> Format {
        Format {
            format_id: id.to_owned(),
            ext: "mp4".to_owned(),
            height,
            vcodec: vcodec.map(str::to_owned),
            acodec: acodec.map(str::to_owned),
            tbr: Some(tbr),
            ..Default::default()
        }
    }

    #[test]
    fn default_sort_prefers_higher_res_and_codec() {
        let mut formats = vec![
            mk_format("360p", Some(360), Some("avc1"), Some("mp4a"), 500.0),
            mk_format("1080p_avc", Some(1080), Some("avc1"), Some("none"), 3000.0),
            mk_format("1080p_av1", Some(1080), Some("av01"), Some("none"), 2200.0),
            mk_format("audio", None, Some("none"), Some("opus"), 128.0),
        ];
        sort_formats(&mut formats, None);
        assert_eq!(formats[0].format_id, "1080p_av1");
        assert_eq!(formats[1].format_id, "1080p_avc");
        assert_eq!(formats[2].format_id, "360p");
        assert_eq!(formats[3].format_id, "audio");
    }

    #[test]
    fn sort_spec_res_cap() {
        let mut formats = vec![
            mk_format("2160p", Some(2160), Some("vp9"), Some("none"), 8000.0),
            mk_format("1080p", Some(1080), Some("avc1"), Some("none"), 3000.0),
            mk_format("720p", Some(720), Some("avc1"), Some("none"), 1500.0),
        ];
        let spec = FormatSortSpec::parse("res:1080").unwrap();
        sort_formats(&mut formats, Some(&spec));
        assert_eq!(formats[0].format_id, "1080p");
    }
}
