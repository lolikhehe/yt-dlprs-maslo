use std::borrow::Cow;
use std::path::PathBuf;

use crate::error::CoreError;
use crate::model::MediaInfo;

#[derive(Debug, Clone)]
pub struct OutputTemplate {
    raw: String,
    tokens: Vec<Token>,
}

#[derive(Debug, Clone)]
enum Token {
    Literal(String),
    Field {
        alternatives: Vec<String>,
        default: Option<String>,
        spec: FormatSpec,
    },
}

#[derive(Debug, Clone)]
struct FormatSpec {
    kind: char,
    zero_pad: usize,
}

impl OutputTemplate {
    pub fn parse(template: &str) -> Result<Self, CoreError> {
        let mut tokens = Vec::new();
        let bytes = template.as_bytes();
        let mut i = 0;
        let mut lit_start = 0;

        while i < bytes.len() {
            if bytes[i] == b'%' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'%' {
                    if i > lit_start {
                        tokens.push(Token::Literal(template[lit_start..i].to_owned()));
                    }
                    tokens.push(Token::Literal("%".to_owned()));
                    i += 2;
                    lit_start = i;
                    continue;
                }
                if i + 1 < bytes.len() && bytes[i + 1] == b'(' {
                    if i > lit_start {
                        tokens.push(Token::Literal(template[lit_start..i].to_owned()));
                    }
                    let close_rel = template[i + 2..].find(')').ok_or_else(|| {
                        CoreError::InvalidTemplate(format!(
                            "unclosed '%(' in template '{template}'"
                        ))
                    })?;
                    let expr = &template[i + 2..i + 2 + close_rel];
                    let after_paren = i + 2 + close_rel + 1;
                    let (spec, consumed) = parse_format_spec(&template[after_paren..])?;

                    let (fields_part, default) = if let Some((lhs, rhs)) = expr.split_once('|') {
                        (lhs, Some(rhs.to_owned()))
                    } else {
                        (expr, None)
                    };
                    let alternatives: Vec<String> = fields_part
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    if alternatives.is_empty() {
                        return Err(CoreError::InvalidTemplate(format!(
                            "empty field expression in '{template}'"
                        )));
                    }

                    tokens.push(Token::Field {
                        alternatives,
                        default,
                        spec,
                    });
                    i = after_paren + consumed;
                    lit_start = i;
                    continue;
                }
            }
            i += 1;
        }

        if lit_start < template.len() {
            tokens.push(Token::Literal(template[lit_start..].to_owned()));
        }

        Ok(Self {
            raw: template.to_owned(),
            tokens,
        })
    }

    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    #[must_use]
    pub fn render(
        &self,
        info: &MediaInfo,
        ext_override: Option<&str>,
        restrict_ascii: bool,
        windows_safe: bool,
    ) -> PathBuf {
        let mut raw_out = String::new();
        for tok in &self.tokens {
            match tok {
                Token::Literal(s) => raw_out.push_str(s),
                Token::Field {
                    alternatives,
                    default,
                    spec,
                } => {
                    let value = resolve_alternatives(info, ext_override, alternatives)
                        .unwrap_or_else(|| Cow::Borrowed(default.as_deref().unwrap_or("NA")));
                    let formatted = apply_spec(&value, spec);
                    let sanitized = sanitize_component(&formatted, restrict_ascii, windows_safe);
                    raw_out.push_str(&sanitized);
                }
            }
        }

        // Split on path separators and sanitize each component individually,
        // preserving POSIX leading `/` and Windows `X:\` drive roots.
        let mut path = PathBuf::new();
        let raw_bytes = raw_out.as_bytes();
        let rest = if let Some(stripped) = raw_out.strip_prefix('/') {
            path.push("/");
            stripped
        } else if raw_bytes.len() >= 3
            && raw_bytes[0].is_ascii_alphabetic()
            && raw_bytes[1] == b':'
            && (raw_bytes[2] == b'/' || raw_bytes[2] == b'\\')
        {
            let drive = raw_bytes[0] as char;
            path.push(format!("{drive}:{}", std::path::MAIN_SEPARATOR));
            &raw_out[3..]
        } else {
            raw_out.as_str()
        };

        let mut parts = rest.split(['/', '\\']).peekable();
        let mut idx = 0_usize;

        while let Some(part) = parts.next() {
            let is_last = parts.peek().is_none();
            let cur_idx = idx;
            idx += 1;
            if part.is_empty() {
                continue;
            }
            if cur_idx == 0 && (part == "." || (part.len() == 2 && part.as_bytes()[1] == b':')) {
                path.push(part);
                continue;
            }
            if part == ".." {
                path.push("__");
                continue;
            }
            let clean = if is_last {
                sanitize_filename(part, restrict_ascii, windows_safe)
            } else {
                sanitize_component(part, restrict_ascii, windows_safe)
            };
            if !clean.is_empty() {
                path.push(clean);
            }
        }

        if path.as_os_str().is_empty() {
            PathBuf::from("output")
        } else {
            path
        }
    }
}

fn parse_format_spec(rest: &str) -> Result<(FormatSpec, usize), CoreError> {
    let mut len = 0;
    for (idx, ch) in rest.char_indices() {
        if matches!(ch, 's' | 'd' | 'f') {
            let num_part = &rest[..idx];
            let zero_pad = if let Some(stripped) = num_part.strip_prefix('0') {
                stripped.parse::<usize>().unwrap_or(0)
            } else {
                num_part.parse::<usize>().unwrap_or(0)
            };
            len = idx + ch.len_utf8();
            return Ok((FormatSpec { kind: ch, zero_pad }, len));
        }
        if !ch.is_ascii_digit() && ch != '.' {
            break;
        }
    }
    if len == 0 {
        return Ok((
            FormatSpec {
                kind: 's',
                zero_pad: 0,
            },
            0,
        ));
    }
    Err(CoreError::InvalidTemplate(
        "invalid format specifier".to_owned(),
    ))
}

fn resolve_alternatives<'a>(
    info: &'a MediaInfo,
    ext_override: Option<&'a str>,
    alts: &[String],
) -> Option<Cow<'a, str>> {
    for key in alts {
        if let Some(val) = lookup_field(info, ext_override, key)
            && !val.is_empty()
        {
            return Some(val);
        }
    }
    None
}

fn lookup_field<'a>(
    info: &'a MediaInfo,
    ext_override: Option<&'a str>,
    key: &str,
) -> Option<Cow<'a, str>> {
    match key {
        "id" => Some(Cow::Borrowed(info.id.as_str())),
        "title" | "fulltitle" => Some(Cow::Borrowed(info.title.as_str())),
        "track" => info.track.as_deref().map(Cow::Borrowed),
        "artist" => info.artist.as_deref().map(Cow::Borrowed),
        "creator" => info.creator.as_deref().map(Cow::Borrowed),
        "album" => info.album.as_deref().map(Cow::Borrowed),
        "ext" => Some(Cow::Borrowed(ext_override.unwrap_or(info.ext.as_str()))),
        "extractor" => Some(Cow::Borrowed(info.extractor.as_str())),
        "extractor_key" => Some(Cow::Borrowed(info.extractor_key.as_str())),
        "uploader" => info.uploader.as_deref().map(Cow::Borrowed),
        "uploader_id" => info.uploader_id.as_deref().map(Cow::Borrowed),
        "channel" => info.channel.as_deref().map(Cow::Borrowed),
        "channel_id" => info.channel_id.as_deref().map(Cow::Borrowed),
        "upload_date" => info.upload_date.as_deref().map(Cow::Borrowed),
        "duration" => info.duration.map(|d| Cow::Owned(format!("{d:.0}"))),
        "view_count" => info.view_count.map(|v| Cow::Owned(v.to_string())),
        "like_count" => info.like_count.map(|v| Cow::Owned(v.to_string())),
        "webpage_url" => Some(Cow::Borrowed(info.webpage_url.as_str())),
        _ => None,
    }
}

fn apply_spec<'a>(val: &'a str, spec: &FormatSpec) -> Cow<'a, str> {
    if spec.kind == 'd'
        && spec.zero_pad > 0
        && let Ok(n) = val.trim().parse::<i64>()
    {
        return Cow::Owned(format!("{n:0>width$}", width = spec.zero_pad));
    }
    Cow::Borrowed(val)
}

#[must_use]
pub fn sanitize_filename(name: &str, restrict_ascii: bool, windows_safe: bool) -> String {
    let mut cleaned = sanitize_component(name, restrict_ascii, windows_safe);

    // Clamp length while preserving extension
    if cleaned.chars().count() > 200 {
        if let Some((stem, ext)) = cleaned.rsplit_once('.')
            && ext.len() <= 16
        {
            let max_stem = 200 - ext.len() - 1;
            let truncated: String = stem.chars().take(max_stem).collect();
            cleaned = format!("{truncated}.{ext}");
        } else {
            cleaned = cleaned.chars().take(200).collect();
        }
    }

    if cleaned.is_empty() {
        "download".to_owned()
    } else {
        cleaned
    }
}

fn sanitize_component(input: &str, restrict_ascii: bool, windows_safe: bool) -> String {
    let force_win = windows_safe || cfg!(windows);
    let mut out = String::with_capacity(input.len());

    for ch in input.chars() {
        if ch.is_control() {
            continue;
        }
        let replaced = match ch {
            '/' | '\\' | '\0' => '_',
            '<' | '>' | ':' | '"' | '|' | '?' | '*' if force_win => '_',
            _ => ch,
        };
        if restrict_ascii {
            if replaced.is_ascii_alphanumeric() || matches!(replaced, '-' | '_' | '.') {
                out.push(replaced);
            } else {
                out.push('_');
            }
        } else {
            out.push(replaced);
        }
    }

    if force_win {
        while out.ends_with(' ') || out.ends_with('.') {
            out.pop();
        }
    }

    let trimmed_end_len = out.trim_end().len();
    out.truncate(trimmed_end_len);
    let leading_ws = out.len() - out.trim_start().len();
    if leading_ws > 0 {
        out.drain(..leading_ws);
    }

    if out == "." || out == ".." {
        out.clear();
        out.push('_');
        return out;
    }

    if force_win && is_windows_reserved(&out) {
        out.insert(0, '_');
    }
    out
}

fn is_windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    match stem.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            let bytes = stem.as_bytes();
            (b'1'..=b'9').contains(&bytes[3])
                && (bytes[..3].eq_ignore_ascii_case(b"COM")
                    || bytes[..3].eq_ignore_ascii_case(b"LPT"))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn renders_template_with_fallback_and_sanitization() {
        let info = MediaInfo {
            id: "abc123".into(),
            title: "Hello: World? <Test>/File".into(),
            channel: Some("MyChannel".into()),
            ext: "mp4".into(),
            ..Default::default()
        };
        let tmpl =
            OutputTemplate::parse("%(uploader,channel|NA)s - %(title)s [%(id)s].%(ext)s").unwrap();
        let path = tmpl.render(&info, Some("mkv"), false, true);
        assert_eq!(
            path.to_string_lossy(),
            "MyChannel - Hello_ World_ _Test__File [abc123].mkv"
        );
    }

    #[test]
    fn protects_windows_reserved_names() {
        assert_eq!(sanitize_filename("CON.mp4", false, true), "_CON.mp4");
        assert_eq!(sanitize_filename("nul", false, true), "_nul");
        assert_eq!(sanitize_filename("test...", false, true), "test");
    }

    #[test]
    fn preserves_absolute_posix_and_windows_paths() {
        let info = MediaInfo {
            id: "1".into(),
            title: "song".into(),
            ext: "m4a".into(),
            ..Default::default()
        };
        let posix_tmpl = OutputTemplate::parse("/data/dl/audio.%(ext)s").unwrap();
        let posix_path = posix_tmpl.render(&info, Some("m4a"), false, false);
        assert_eq!(
            posix_path.to_string_lossy().replace('\\', "/"),
            "/data/dl/audio.m4a"
        );

        let win_tmpl = OutputTemplate::parse(r"C:\data\dl\audio.%(ext)s").unwrap();
        let win_path = win_tmpl.render(&info, Some("m4a"), false, true);
        let win_str = win_path.to_string_lossy();
        assert!(
            win_str.starts_with("C:\\") || win_str.starts_with("C:/"),
            "got {win_str}"
        );
        assert!(win_str.ends_with("audio.m4a"), "got {win_str}");
    }

    proptest! {
        #[test]
        fn sanitizer_never_produces_illegal_windows_chars_or_traversal(s in "\\PC*") {
            let out = sanitize_filename(&s, false, true);
            assert_ne!(out, "");
            assert_ne!(out, ".");
            assert_ne!(out, "..");
            assert!(!out.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')));
        }
    }
}
