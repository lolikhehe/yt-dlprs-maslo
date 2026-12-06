use std::borrow::Cow;
use std::cmp::Ordering;

use crate::error::CoreError;
use crate::format_sort::{FormatSortSpec, compare_formats};
use crate::model::{DownloadSelection, Format};

#[derive(Debug, Clone, PartialEq)]
pub enum FilterOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    StartsWith,
    EndsWith,
    Contains,
    Exists,
    NotExists,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormatFilter {
    pub field: String,
    pub op: FilterOp,
    pub value: Option<String>,
    pub allow_missing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectorKind {
    Best,
    Worst,
    BestVideo,
    WorstVideo,
    BestAudio,
    WorstAudio,
    BestVideoStar,
    WorstVideoStar,
    BestAudioStar,
    WorstAudioStar,
    All,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FormatSelector {
    Comma(Vec<FormatSelector>),
    Fallback(Vec<FormatSelector>),
    Merge(Box<FormatSelector>, Box<FormatSelector>),
    Kind {
        kind: SelectorKind,
        filters: Vec<FormatFilter>,
    },
    Id {
        id: String,
        filters: Vec<FormatFilter>,
    },
}

impl FormatSelector {
    pub fn parse(input: &str) -> Result<Self, CoreError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidFormatSelector(
                "empty format selector".to_owned(),
            ));
        }
        let mut parser = Parser::new(trimmed);
        let expr = parser.parse_comma()?;
        parser.skip_ws();
        if !parser.is_eof() {
            return Err(CoreError::InvalidFormatSelector(format!(
                "unexpected trailing token at '{}'",
                parser.rest()
            )));
        }
        Ok(expr)
    }

    pub fn evaluate(
        &self,
        formats: &[Format],
        sort_spec: Option<&FormatSortSpec>,
    ) -> Result<Vec<DownloadSelection>, CoreError> {
        let mut sorted: Vec<&Format> = formats.iter().collect();
        sorted.sort_by(|a, b| compare_formats(a, b, sort_spec));

        let res = self.eval_sorted(&sorted)?;
        if res.is_empty() {
            return Err(CoreError::NoMatchingFormat(
                "no format matched selector".to_owned(),
            ));
        }
        Ok(res)
    }

    fn eval_sorted(&self, sorted: &[&Format]) -> Result<Vec<DownloadSelection>, CoreError> {
        match self {
            Self::Comma(items) => {
                let mut out = Vec::new();
                for item in items {
                    if let Ok(mut found) = item.eval_sorted(sorted) {
                        out.append(&mut found);
                    }
                }
                if out.is_empty() {
                    return Err(CoreError::NoMatchingFormat(
                        "no comma branch matched".to_owned(),
                    ));
                }
                Ok(out)
            }
            Self::Fallback(items) => {
                for item in items {
                    if let Ok(found) = item.eval_sorted(sorted)
                        && !found.is_empty()
                    {
                        return Ok(found);
                    }
                }
                Err(CoreError::NoMatchingFormat(
                    "no fallback branch matched".to_owned(),
                ))
            }
            Self::Merge(left, right) => {
                let left_res = left.eval_sorted(sorted)?;
                let right_res = right.eval_sorted(sorted)?;
                let Some(DownloadSelection::Single(video)) = left_res.into_iter().next() else {
                    return Err(CoreError::InvalidFormatSelector(
                        "left side of '+' must select a single format".to_owned(),
                    ));
                };
                let Some(DownloadSelection::Single(audio)) = right_res.into_iter().next() else {
                    return Err(CoreError::InvalidFormatSelector(
                        "right side of '+' must select a single format".to_owned(),
                    ));
                };
                if video.format_id == audio.format_id {
                    return Ok(vec![DownloadSelection::Single(video)]);
                }
                Ok(vec![DownloadSelection::Merge { video, audio }])
            }
            Self::Kind { kind, filters } => {
                let matches_filters = |f: &&Format| filters.iter().all(|flt| flt.matches(f));
                match kind {
                    SelectorKind::All => {
                        let out: Vec<DownloadSelection> = sorted
                            .iter()
                            .copied()
                            .filter(|f| matches_filters(f))
                            .cloned()
                            .map(DownloadSelection::Single)
                            .collect();
                        if out.is_empty() {
                            return Err(CoreError::NoMatchingFormat(format!(
                                "no formats matched {kind:?}"
                            )));
                        }
                        Ok(out)
                    }
                    SelectorKind::Best => {
                        let mut first_filtered: Option<&Format> = None;
                        for &f in sorted {
                            if !matches_filters(&f) {
                                continue;
                            }
                            if f.is_muxed() {
                                return Ok(vec![DownloadSelection::Single(f.clone())]);
                            }
                            if first_filtered.is_none() {
                                first_filtered = Some(f);
                            }
                        }
                        first_filtered
                            .map(|f| vec![DownloadSelection::Single(f.clone())])
                            .ok_or_else(|| {
                                CoreError::NoMatchingFormat(format!("no formats matched {kind:?}"))
                            })
                    }
                    SelectorKind::Worst => {
                        let mut last_filtered: Option<&Format> = None;
                        for &f in sorted.iter().rev() {
                            if !matches_filters(&f) {
                                continue;
                            }
                            if f.is_muxed() {
                                return Ok(vec![DownloadSelection::Single(f.clone())]);
                            }
                            if last_filtered.is_none() {
                                last_filtered = Some(f);
                            }
                        }
                        last_filtered
                            .map(|f| vec![DownloadSelection::Single(f.clone())])
                            .ok_or_else(|| {
                                CoreError::NoMatchingFormat(format!("no formats matched {kind:?}"))
                            })
                    }
                    SelectorKind::BestVideo
                    | SelectorKind::BestAudio
                    | SelectorKind::BestVideoStar
                    | SelectorKind::BestAudioStar => {
                        let pred = kind_predicate(*kind);
                        sorted
                            .iter()
                            .copied()
                            .find(|f| pred(f) && matches_filters(f))
                            .map(|f| vec![DownloadSelection::Single(f.clone())])
                            .ok_or_else(|| {
                                CoreError::NoMatchingFormat(format!("no formats matched {kind:?}"))
                            })
                    }
                    SelectorKind::WorstVideo
                    | SelectorKind::WorstAudio
                    | SelectorKind::WorstVideoStar
                    | SelectorKind::WorstAudioStar => {
                        let pred = kind_predicate(*kind);
                        sorted
                            .iter()
                            .rev()
                            .copied()
                            .find(|f| pred(f) && matches_filters(f))
                            .map(|f| vec![DownloadSelection::Single(f.clone())])
                            .ok_or_else(|| {
                                CoreError::NoMatchingFormat(format!("no formats matched {kind:?}"))
                            })
                    }
                }
            }
            Self::Id { id, filters } => {
                let found = sorted
                    .iter()
                    .copied()
                    .find(|f| f.format_id == *id && filters.iter().all(|flt| flt.matches(f)));
                match found {
                    Some(f) => Ok(vec![DownloadSelection::Single(f.clone())]),
                    None => Err(CoreError::NoMatchingFormat(format!(
                        "format id '{id}' not found"
                    ))),
                }
            }
        }
    }
}

pub fn select_formats(
    formats: &[Format],
    selector: &str,
    sort_spec: Option<&FormatSortSpec>,
) -> Result<Vec<DownloadSelection>, CoreError> {
    let parsed = FormatSelector::parse(selector)?;
    parsed.evaluate(formats, sort_spec)
}

fn kind_predicate(kind: SelectorKind) -> fn(&Format) -> bool {
    match kind {
        SelectorKind::BestVideo | SelectorKind::WorstVideo => Format::is_video_only,
        SelectorKind::BestAudio | SelectorKind::WorstAudio => Format::is_audio_only,
        SelectorKind::BestVideoStar | SelectorKind::WorstVideoStar => Format::has_video,
        SelectorKind::BestAudioStar | SelectorKind::WorstAudioStar => Format::has_audio,
        SelectorKind::Best | SelectorKind::Worst | SelectorKind::All => |_| true,
    }
}

impl FormatFilter {
    #[must_use]
    pub fn matches(&self, format: &Format) -> bool {
        let field_name: Cow<'_, str> = if self.field.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(self.field.to_ascii_lowercase())
        } else {
            Cow::Borrowed(self.field.as_str())
        };
        match self.op {
            FilterOp::Exists => Self::field_exists(format, &field_name),
            FilterOp::NotExists => !Self::field_exists(format, &field_name),
            _ => {
                let Some(expected) = self.value.as_deref() else {
                    return false;
                };
                match get_field_value(format, &field_name) {
                    FieldValue::None => self.allow_missing,
                    FieldValue::Number(actual) => {
                        let Some(target) = parse_numeric_with_suffix(expected) else {
                            return false;
                        };
                        compare_f64(&self.op, actual, target)
                    }
                    FieldValue::Text(actual) => compare_text(&self.op, actual, expected),
                }
            }
        }
    }

    fn field_exists(format: &Format, field: &str) -> bool {
        !matches!(get_field_value(format, field), FieldValue::None)
    }
}

enum FieldValue<'a> {
    None,
    Number(f64),
    Text(&'a str),
}

fn get_field_value<'a>(f: &'a Format, field: &str) -> FieldValue<'a> {
    match field {
        "width" => f
            .width
            .map_or(FieldValue::None, |v| FieldValue::Number(f64::from(v))),
        "height" => f
            .height
            .map_or(FieldValue::None, |v| FieldValue::Number(f64::from(v))),
        "fps" => f.fps.map_or(FieldValue::None, FieldValue::Number),
        "tbr" => f
            .effective_tbr()
            .map_or(FieldValue::None, FieldValue::Number),
        "vbr" => f.vbr.map_or(FieldValue::None, FieldValue::Number),
        "abr" => f.abr.map_or(FieldValue::None, FieldValue::Number),
        "asr" => f
            .asr
            .map_or(FieldValue::None, |v| FieldValue::Number(f64::from(v))),
        "filesize" => f
            .filesize
            .map_or(FieldValue::None, |v| FieldValue::Number(v as f64)),
        "filesize_approx" => f
            .effective_filesize()
            .map_or(FieldValue::None, |v| FieldValue::Number(v as f64)),
        "quality" => f.quality.map_or(FieldValue::None, FieldValue::Number),
        "ext" => FieldValue::Text(f.ext.as_str()),
        "format_id" | "id" => FieldValue::Text(f.format_id.as_str()),
        "format_note" => f
            .format_note
            .as_deref()
            .map_or(FieldValue::None, FieldValue::Text),
        "vcodec" => f
            .vcodec
            .as_deref()
            .filter(|v| !v.eq_ignore_ascii_case("none"))
            .map_or(FieldValue::None, FieldValue::Text),
        "acodec" => f
            .acodec
            .as_deref()
            .filter(|v| !v.eq_ignore_ascii_case("none"))
            .map_or(FieldValue::None, FieldValue::Text),
        "protocol" | "proto" => FieldValue::Text(f.protocol.as_str()),
        "language" | "lang" => f
            .language
            .as_deref()
            .map_or(FieldValue::None, FieldValue::Text),
        _ => FieldValue::None,
    }
}

fn compare_f64(op: &FilterOp, actual: f64, target: f64) -> bool {
    let ord = actual.partial_cmp(&target).unwrap_or(Ordering::Equal);
    match op {
        FilterOp::Eq => (actual - target).abs() < 1e-6,
        FilterOp::Ne => (actual - target).abs() >= 1e-6,
        FilterOp::Lt => ord == Ordering::Less,
        FilterOp::Le => matches!(ord, Ordering::Less | Ordering::Equal),
        FilterOp::Gt => ord == Ordering::Greater,
        FilterOp::Ge => matches!(ord, Ordering::Greater | Ordering::Equal),
        _ => false,
    }
}

fn compare_text(op: &FilterOp, actual: &str, expected: &str) -> bool {
    let a = actual.as_bytes();
    let e = expected.as_bytes();
    match op {
        FilterOp::Eq => actual.eq_ignore_ascii_case(expected),
        FilterOp::Ne => !actual.eq_ignore_ascii_case(expected),
        FilterOp::StartsWith => a.len() >= e.len() && a[..e.len()].eq_ignore_ascii_case(e),
        FilterOp::EndsWith => a.len() >= e.len() && a[a.len() - e.len()..].eq_ignore_ascii_case(e),
        FilterOp::Contains => e.is_empty() || a.windows(e.len()).any(|w| w.eq_ignore_ascii_case(e)),
        _ => false,
    }
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    {
        Some(&s[..s.len() - suffix.len()])
    } else {
        None
    }
}

#[must_use]
pub fn parse_numeric_with_suffix(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num_str, mult) = if let Some(n) =
        strip_suffix_ignore_ascii_case(s, "gib").or_else(|| strip_suffix_ignore_ascii_case(s, "gb"))
    {
        (n, 1_073_741_824.0)
    } else if let Some(n) =
        strip_suffix_ignore_ascii_case(s, "mib").or_else(|| strip_suffix_ignore_ascii_case(s, "mb"))
    {
        (n, 1_048_576.0)
    } else if let Some(n) =
        strip_suffix_ignore_ascii_case(s, "kib").or_else(|| strip_suffix_ignore_ascii_case(s, "kb"))
    {
        (n, 1024.0)
    } else if let Some(n) = strip_suffix_ignore_ascii_case(s, "g") {
        (n, 1_073_741_824.0)
    } else if let Some(n) = strip_suffix_ignore_ascii_case(s, "m") {
        (n, 1_048_576.0)
    } else if let Some(n) = strip_suffix_ignore_ascii_case(s, "k") {
        (n, 1024.0)
    } else if let Some(n) = strip_suffix_ignore_ascii_case(s, "b") {
        (n, 1.0)
    } else {
        (s, 1.0)
    };
    let val: f64 = num_str.trim().parse().ok()?;
    Some(val * mult)
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek_char() {
            if c.is_whitespace() {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
    }

    fn consume_char(&mut self, expected: char) -> bool {
        self.skip_ws();
        if self.peek_char() == Some(expected) {
            self.pos += expected.len_utf8();
            true
        } else {
            false
        }
    }

    fn parse_comma(&mut self) -> Result<FormatSelector, CoreError> {
        let mut items = vec![self.parse_fallback()?];
        while self.consume_char(',') {
            items.push(self.parse_fallback()?);
        }
        if items.len() == 1 {
            Ok(items.pop().expect("len == 1"))
        } else {
            Ok(FormatSelector::Comma(items))
        }
    }

    fn parse_fallback(&mut self) -> Result<FormatSelector, CoreError> {
        let mut items = vec![self.parse_merge()?];
        while self.consume_char('/') {
            items.push(self.parse_merge()?);
        }
        if items.len() == 1 {
            Ok(items.pop().expect("len == 1"))
        } else {
            Ok(FormatSelector::Fallback(items))
        }
    }

    fn parse_merge(&mut self) -> Result<FormatSelector, CoreError> {
        let mut expr = self.parse_atom()?;
        while self.consume_char('+') {
            let rhs = self.parse_atom()?;
            expr = FormatSelector::Merge(Box::new(expr), Box::new(rhs));
        }
        Ok(expr)
    }

    fn parse_atom(&mut self) -> Result<FormatSelector, CoreError> {
        self.skip_ws();
        if self.consume_char('(') {
            let inner = self.parse_comma()?;
            if !self.consume_char(')') {
                return Err(CoreError::InvalidFormatSelector(
                    "unclosed '(' in format selector".to_owned(),
                ));
            }
            return Ok(inner);
        }

        let start = self.pos;
        while let Some(c) = self.peek_char() {
            if matches!(c, ',' | '/' | '+' | '(' | ')' | '[') || c.is_whitespace() {
                break;
            }
            self.pos += c.len_utf8();
        }
        let ident = &self.src[start..self.pos];
        let filters = self.parse_filters()?;

        if ident.is_empty() && filters.is_empty() {
            return Err(CoreError::InvalidFormatSelector(format!(
                "expected format selector near '{}'",
                self.rest()
            )));
        }

        let kind = match ident {
            "" | "b" | "best" => Some(SelectorKind::Best),
            "w" | "worst" => Some(SelectorKind::Worst),
            "bv" | "bestvideo" => Some(SelectorKind::BestVideo),
            "wv" | "worstvideo" => Some(SelectorKind::WorstVideo),
            "ba" | "bestaudio" => Some(SelectorKind::BestAudio),
            "wa" | "worstaudio" => Some(SelectorKind::WorstAudio),
            "bv*" | "bestvideo*" => Some(SelectorKind::BestVideoStar),
            "wv*" | "worstvideo*" => Some(SelectorKind::WorstVideoStar),
            "ba*" | "bestaudio*" => Some(SelectorKind::BestAudioStar),
            "wa*" | "worstaudio*" => Some(SelectorKind::WorstAudioStar),
            "all" => Some(SelectorKind::All),
            _ => None,
        };

        if let Some(kind) = kind {
            Ok(FormatSelector::Kind { kind, filters })
        } else {
            Ok(FormatSelector::Id {
                id: ident.to_owned(),
                filters,
            })
        }
    }

    fn parse_filters(&mut self) -> Result<Vec<FormatFilter>, CoreError> {
        let mut filters = Vec::new();
        loop {
            self.skip_ws();
            if self.peek_char() != Some('[') {
                break;
            }
            self.pos += 1; // '['
            let start = self.pos;
            while let Some(c) = self.peek_char() {
                if c == ']' {
                    break;
                }
                self.pos += c.len_utf8();
            }
            if self.peek_char() != Some(']') {
                return Err(CoreError::InvalidFormatSelector(
                    "unclosed '[' in format filter".to_owned(),
                ));
            }
            let inner = self.src[start..self.pos].trim();
            self.pos += 1; // ']'
            if inner.is_empty() {
                return Err(CoreError::InvalidFormatSelector(
                    "empty '[]' format filter".to_owned(),
                ));
            }
            filters.push(parse_single_filter(inner)?);
        }
        Ok(filters)
    }
}

fn parse_single_filter(expr: &str) -> Result<FormatFilter, CoreError> {
    let ops = [
        ("!=", FilterOp::Ne),
        ("<=", FilterOp::Le),
        (">=", FilterOp::Ge),
        ("^=", FilterOp::StartsWith),
        ("$=", FilterOp::EndsWith),
        ("*=", FilterOp::Contains),
        ("=", FilterOp::Eq),
        ("<", FilterOp::Lt),
        (">", FilterOp::Gt),
    ];

    for (sym, op) in ops {
        if let Some((lhs, rhs)) = expr.split_once(sym) {
            let field = lhs.trim();
            if field.is_empty() {
                return Err(CoreError::InvalidFormatSelector(format!(
                    "missing field name in filter '[{expr}]'"
                )));
            }
            let (allow_missing, val_raw) = if let Some(rest) = rhs.trim_start().strip_prefix('?') {
                (true, rest.trim())
            } else {
                (false, rhs.trim())
            };
            let value = strip_quotes(val_raw).to_owned();
            return Ok(FormatFilter {
                field: field.to_ascii_lowercase(),
                op,
                value: Some(value),
                allow_missing,
            });
        }
    }

    if let Some(field) = expr.strip_prefix('!') {
        let field = field.trim();
        if field.is_empty() {
            return Err(CoreError::InvalidFormatSelector(format!(
                "invalid negation filter '[{expr}]'"
            )));
        }
        Ok(FormatFilter {
            field: field.to_ascii_lowercase(),
            op: FilterOp::NotExists,
            value: None,
            allow_missing: false,
        })
    } else {
        Ok(FormatFilter {
            field: expr.to_ascii_lowercase(),
            op: FilterOp::Exists,
            value: None,
            allow_missing: false,
        })
    }
}

fn strip_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sample_formats() -> Vec<Format> {
        vec![
            Format {
                format_id: "18".into(),
                ext: "mp4".into(),
                width: Some(640),
                height: Some(360),
                vcodec: Some("avc1".into()),
                acodec: Some("mp4a".into()),
                tbr: Some(500.0),
                filesize: Some(10_000_000),
                ..Default::default()
            },
            Format {
                format_id: "137".into(),
                ext: "mp4".into(),
                width: Some(1920),
                height: Some(1080),
                vcodec: Some("avc1".into()),
                acodec: Some("none".into()),
                tbr: Some(4000.0),
                filesize: Some(80_000_000),
                ..Default::default()
            },
            Format {
                format_id: "248".into(),
                ext: "webm".into(),
                width: Some(1920),
                height: Some(1080),
                vcodec: Some("vp9".into()),
                acodec: Some("none".into()),
                tbr: Some(3200.0),
                filesize: Some(65_000_000),
                ..Default::default()
            },
            Format {
                format_id: "251".into(),
                ext: "webm".into(),
                vcodec: Some("none".into()),
                acodec: Some("opus".into()),
                abr: Some(160.0),
                tbr: Some(160.0),
                filesize: Some(3_000_000),
                ..Default::default()
            },
            Format {
                format_id: "140".into(),
                ext: "m4a".into(),
                vcodec: Some("none".into()),
                acodec: Some("mp4a".into()),
                abr: Some(128.0),
                tbr: Some(128.0),
                filesize: Some(2_500_000),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn selects_bv_plus_ba() {
        let formats = sample_formats();
        let selected = select_formats(&formats, "bv*+ba/b", None).unwrap();
        assert_eq!(selected.len(), 1);
        match &selected[0] {
            DownloadSelection::Merge { video, audio } => {
                assert_eq!(video.format_id, "248");
                assert_eq!(audio.format_id, "251");
            }
            DownloadSelection::Single(_) => panic!("expected merge selection"),
        }
    }

    #[test]
    fn selects_filtered_mp4_merge() {
        let formats = sample_formats();
        let selected =
            select_formats(&formats, "bv[ext=mp4][height<=1080]+ba[ext=m4a]/b", None).unwrap();
        match &selected[0] {
            DownloadSelection::Merge { video, audio } => {
                assert_eq!(video.format_id, "137");
                assert_eq!(audio.format_id, "140");
            }
            DownloadSelection::Single(_) => panic!("expected merge selection"),
        }
    }

    #[test]
    fn selects_fallback_and_filesize_filter() {
        let formats = sample_formats();
        let selected =
            select_formats(&formats, "(bv[filesize<50M]+ba)/b[filesize<=20M]", None).unwrap();
        match &selected[0] {
            DownloadSelection::Single(f) => assert_eq!(f.format_id, "18"),
            DownloadSelection::Merge { .. } => panic!("expected fallback to muxed 18"),
        }
    }

    #[test]
    fn selects_comma_multi_and_id() {
        let formats = sample_formats();
        let selected = select_formats(&formats, "137,251", None).unwrap();
        assert_eq!(selected.len(), 2);
    }

    proptest! {
        #[test]
        fn parser_never_panics_on_arbitrary_input(s in "\\PC*") {
            let _ = FormatSelector::parse(&s);
        }
    }
}
