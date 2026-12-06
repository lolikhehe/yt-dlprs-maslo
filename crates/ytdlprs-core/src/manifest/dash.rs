use std::fmt::Write as _;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::CoreError;
use crate::manifest::hls::{is_simple_relative_uri, url_dir_prefix};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashSegment {
    pub url: String,
    pub byte_range: Option<(u64, u64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DashRepresentation {
    pub id: String,
    pub mime_type: Option<String>,
    pub codecs: Option<String>,
    pub bandwidth: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub audio_sampling_rate: Option<u32>,
    pub language: Option<String>,
    pub init_url: Option<String>,
    pub init_byte_range: Option<(u64, u64)>,
    pub segments: Vec<DashSegment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DashManifest {
    pub is_live: bool,
    pub duration_seconds: Option<f64>,
    pub representations: Vec<DashRepresentation>,
}

#[derive(Debug, Clone, Default)]
struct SegmentTemplate {
    initialization: Option<String>,
    media: Option<String>,
    start_number: u64,
    timescale: u64,
    duration: Option<u64>,
    timeline: Vec<TimelineEntry>,
}

#[derive(Debug, Clone)]
struct TimelineEntry {
    t: Option<u64>,
    d: u64,
    r: i64,
}

#[derive(Debug, Clone, Default)]
struct AdaptationContext {
    mime_type: Option<String>,
    codecs: Option<String>,
    language: Option<String>,
    base_url: Option<Url>,
    segment_template: Option<SegmentTemplate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    Mpd,
    Period,
    AdaptationSet,
    Representation,
    SegmentTemplate,
    SegmentList,
    SegmentBase,
    BaseUrl,
    Other,
}

impl Tag {
    fn from_local(name: &str) -> Self {
        match name {
            "MPD" => Self::Mpd,
            "Period" => Self::Period,
            "AdaptationSet" => Self::AdaptationSet,
            "Representation" => Self::Representation,
            "SegmentTemplate" => Self::SegmentTemplate,
            "SegmentList" => Self::SegmentList,
            "SegmentBase" => Self::SegmentBase,
            "BaseURL" => Self::BaseUrl,
            _ => Self::Other,
        }
    }
}

pub fn parse_dash_mpd(xml: &str, base_url: &str) -> Result<DashManifest, CoreError> {
    let mpd_base = Url::parse(base_url).map_err(|e| {
        CoreError::ManifestParse(format!("invalid DASH base URL '{base_url}': {e}"))
    })?;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut manifest = DashManifest::default();
    let mut buf = Vec::new();
    let mut stack: Vec<Tag> = Vec::with_capacity(16);

    let mut mpd_eff_base = mpd_base.clone();
    let mut period_eff_base: Option<Url> = None;
    let mut period_template: Option<SegmentTemplate> = None;
    let mut adaptation: Option<AdaptationContext> = None;
    let mut current_rep: Option<DashRepresentation> = None;
    let mut rep_eff_base: Option<Url> = None;
    let mut rep_template: Option<SegmentTemplate> = None;
    let mut active_template: Option<SegmentTemplate> = None;
    let mut segment_list_urls: Vec<DashSegment> = Vec::new();
    let mut segment_list_init: Option<(String, Option<(u64, u64)>)> = None;
    let mut in_base_url = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                let tag = Tag::from_local(name);
                stack.push(tag);
                match name {
                    "MPD" => parse_mpd_attrs(e, &mut manifest),
                    "Period" => {
                        period_eff_base = None;
                        period_template = None;
                    }
                    "AdaptationSet" => {
                        adaptation = Some(parse_adaptation_attrs(e));
                    }
                    "Representation" => {
                        current_rep = Some(parse_rep_attrs(e, adaptation.as_ref()));
                        rep_eff_base = None;
                        rep_template = None;
                        segment_list_urls.clear();
                        segment_list_init = None;
                    }
                    "SegmentTemplate" => {
                        active_template = Some(parse_segment_template_attrs(e));
                    }
                    "S" => {
                        if let Some(tmpl) = active_template.as_mut()
                            && let Some(entry) = parse_timeline_s(e)
                        {
                            tmpl.timeline.push(entry);
                        }
                    }
                    "Initialization" => {
                        let effective = current_effective_base(
                            &mpd_eff_base,
                            period_eff_base.as_ref(),
                            adaptation.as_ref().and_then(|a| a.base_url.as_ref()),
                            rep_eff_base.as_ref(),
                        );
                        handle_initialization(
                            e,
                            &stack,
                            effective,
                            &mut segment_list_init,
                            &mut current_rep,
                        )?;
                    }
                    "SegmentURL" => {
                        let effective = current_effective_base(
                            &mpd_eff_base,
                            period_eff_base.as_ref(),
                            adaptation.as_ref().and_then(|a| a.base_url.as_ref()),
                            rep_eff_base.as_ref(),
                        );
                        handle_segment_url(e, effective, &mut segment_list_urls)?;
                    }
                    "BaseURL" => in_base_url = true,
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                match name {
                    "MPD" => parse_mpd_attrs(e, &mut manifest),
                    "Representation" => {
                        let mut rep = parse_rep_attrs(e, adaptation.as_ref());
                        let effective = current_effective_base(
                            &mpd_eff_base,
                            period_eff_base.as_ref(),
                            adaptation.as_ref().and_then(|a| a.base_url.as_ref()),
                            None,
                        );
                        let has_explicit_base =
                            adaptation.as_ref().is_some_and(|a| a.base_url.is_some());
                        let mut empty_list = Vec::new();
                        let mut empty_init = None;
                        finalize_representation(
                            &mut rep,
                            &manifest,
                            effective,
                            has_explicit_base,
                            adaptation
                                .as_ref()
                                .and_then(|a| a.segment_template.as_ref())
                                .or(period_template.as_ref()),
                            &mut empty_list,
                            &mut empty_init,
                        )?;
                        manifest.representations.push(rep);
                    }
                    "SegmentTemplate" => {
                        let tmpl = parse_segment_template_attrs(e);
                        assign_template(
                            &stack,
                            tmpl,
                            &mut period_template,
                            &mut adaptation,
                            &mut rep_template,
                        );
                    }
                    "S" => {
                        if let Some(tmpl) = active_template.as_mut()
                            && let Some(entry) = parse_timeline_s(e)
                        {
                            tmpl.timeline.push(entry);
                        }
                    }
                    "Initialization" => {
                        let effective = current_effective_base(
                            &mpd_eff_base,
                            period_eff_base.as_ref(),
                            adaptation.as_ref().and_then(|a| a.base_url.as_ref()),
                            rep_eff_base.as_ref(),
                        );
                        handle_initialization(
                            e,
                            &stack,
                            effective,
                            &mut segment_list_init,
                            &mut current_rep,
                        )?;
                    }
                    "SegmentURL" => {
                        let effective = current_effective_base(
                            &mpd_eff_base,
                            period_eff_base.as_ref(),
                            adaptation.as_ref().and_then(|a| a.base_url.as_ref()),
                            rep_eff_base.as_ref(),
                        );
                        handle_segment_url(e, effective, &mut segment_list_urls)?;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref t)) => {
                if in_base_url {
                    let unescaped = t
                        .unescape()
                        .map_err(|e| CoreError::ManifestParse(e.to_string()))?;
                    let text = unescaped.trim();
                    if !text.is_empty() {
                        match stack.iter().nth_back(1).copied() {
                            Some(Tag::Mpd) => {
                                mpd_eff_base = mpd_base.join(text).map_err(|e| {
                                    CoreError::ManifestParse(format!(
                                        "invalid DASH BaseURL '{text}': {e}"
                                    ))
                                })?;
                            }
                            Some(Tag::Period) => {
                                period_eff_base = Some(mpd_eff_base.join(text).map_err(|e| {
                                    CoreError::ManifestParse(format!(
                                        "invalid DASH BaseURL '{text}': {e}"
                                    ))
                                })?);
                            }
                            Some(Tag::AdaptationSet) => {
                                if let Some(a) = adaptation.as_mut() {
                                    let parent = period_eff_base.as_ref().unwrap_or(&mpd_eff_base);
                                    a.base_url = Some(parent.join(text).map_err(|e| {
                                        CoreError::ManifestParse(format!(
                                            "invalid DASH BaseURL '{text}': {e}"
                                        ))
                                    })?);
                                }
                            }
                            Some(Tag::Representation) => {
                                let parent = adaptation
                                    .as_ref()
                                    .and_then(|a| a.base_url.as_ref())
                                    .or(period_eff_base.as_ref())
                                    .unwrap_or(&mpd_eff_base);
                                rep_eff_base = Some(parent.join(text).map_err(|e| {
                                    CoreError::ManifestParse(format!(
                                        "invalid DASH BaseURL '{text}': {e}"
                                    ))
                                })?);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                match name {
                    "BaseURL" => in_base_url = false,
                    "SegmentTemplate" => {
                        if let Some(tmpl) = active_template.take() {
                            match stack.iter().nth_back(1).copied() {
                                Some(Tag::Period) => period_template = Some(tmpl),
                                Some(Tag::AdaptationSet) => {
                                    if let Some(a) = adaptation.as_mut() {
                                        a.segment_template = Some(tmpl);
                                    }
                                }
                                Some(Tag::Representation) => rep_template = Some(tmpl),
                                _ => {}
                            }
                        }
                    }
                    "Representation" => {
                        if let Some(mut rep) = current_rep.take() {
                            let effective = current_effective_base(
                                &mpd_eff_base,
                                period_eff_base.as_ref(),
                                adaptation.as_ref().and_then(|a| a.base_url.as_ref()),
                                rep_eff_base.as_ref(),
                            );
                            let has_explicit_base = rep_eff_base.is_some()
                                || adaptation.as_ref().is_some_and(|a| a.base_url.is_some());
                            finalize_representation(
                                &mut rep,
                                &manifest,
                                effective,
                                has_explicit_base,
                                rep_template
                                    .as_ref()
                                    .or_else(|| {
                                        adaptation
                                            .as_ref()
                                            .and_then(|a| a.segment_template.as_ref())
                                    })
                                    .or(period_template.as_ref()),
                                &mut segment_list_urls,
                                &mut segment_list_init,
                            )?;
                            manifest.representations.push(rep);
                        }
                    }
                    "AdaptationSet" => {
                        adaptation = None;
                    }
                    _ => {}
                }
                stack.pop();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(CoreError::ManifestParse(format!("MPD XML error: {e}")));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(manifest)
}

#[inline]
fn current_effective_base<'a>(
    mpd: &'a Url,
    period: Option<&'a Url>,
    adapt: Option<&'a Url>,
    rep: Option<&'a Url>,
) -> &'a Url {
    rep.or(adapt).or(period).unwrap_or(mpd)
}

fn resolve_dash_url(
    effective: &Url,
    base_prefix: Option<&str>,
    relative: &str,
) -> Result<String, CoreError> {
    if let Some(prefix) = base_prefix
        && is_simple_relative_uri(relative)
    {
        let mut out = String::with_capacity(prefix.len() + relative.len());
        out.push_str(prefix);
        out.push_str(relative);
        return Ok(out);
    }
    effective
        .join(relative)
        .map(String::from)
        .map_err(|err| CoreError::ManifestParse(format!("invalid DASH URL '{relative}': {err}")))
}

fn handle_segment_url(
    e: &BytesStart<'_>,
    effective: &Url,
    segment_list_urls: &mut Vec<DashSegment>,
) -> Result<(), CoreError> {
    let mut media_val: Option<String> = None;
    let mut byte_range: Option<(u64, u64)> = None;
    for attr in e.attributes().flatten() {
        let Ok(v) = std::str::from_utf8(attr.value.as_ref()) else {
            continue;
        };
        match attr.key.as_ref() {
            b"media" => media_val = Some(v.to_owned()),
            b"mediaRange" => byte_range = parse_range(v),
            _ => {}
        }
    }
    if let Some(media) = media_val {
        let base_prefix = url_dir_prefix(effective);
        let url = resolve_dash_url(effective, base_prefix, &media)?;
        segment_list_urls.push(DashSegment { url, byte_range });
    }
    Ok(())
}

fn handle_initialization(
    e: &BytesStart<'_>,
    stack: &[Tag],
    effective: &Url,
    segment_list_init: &mut Option<(String, Option<(u64, u64)>)>,
    current_rep: &mut Option<DashRepresentation>,
) -> Result<(), CoreError> {
    let mut range: Option<(u64, u64)> = None;
    let mut source: Option<String> = None;
    for attr in e.attributes().flatten() {
        let Ok(v) = std::str::from_utf8(attr.value.as_ref()) else {
            continue;
        };
        match attr.key.as_ref() {
            b"range" => range = parse_range(v),
            b"sourceURL" => source = Some(v.to_owned()),
            _ => {}
        }
    }
    let base_prefix = url_dir_prefix(effective);

    if stack.contains(&Tag::SegmentList) {
        if let Some(src) = source {
            let url = resolve_dash_url(effective, base_prefix, &src)?;
            *segment_list_init = Some((url, range));
        }
    } else if stack.contains(&Tag::SegmentBase)
        && let Some(rep) = current_rep.as_mut()
    {
        if let Some(src) = source {
            let url = resolve_dash_url(effective, base_prefix, &src)?;
            rep.init_url = Some(url);
        }
        rep.init_byte_range = range;
    }
    Ok(())
}

fn assign_template(
    stack: &[Tag],
    tmpl: SegmentTemplate,
    period_template: &mut Option<SegmentTemplate>,
    adaptation: &mut Option<AdaptationContext>,
    rep_template: &mut Option<SegmentTemplate>,
) {
    match stack.last().copied() {
        Some(Tag::Period) => *period_template = Some(tmpl),
        Some(Tag::AdaptationSet) => {
            if let Some(a) = adaptation.as_mut() {
                a.segment_template = Some(tmpl);
            }
        }
        Some(Tag::Representation) => *rep_template = Some(tmpl),
        _ => {}
    }
}

fn finalize_representation(
    rep: &mut DashRepresentation,
    manifest: &DashManifest,
    effective: &Url,
    has_explicit_base: bool,
    template: Option<&SegmentTemplate>,
    segment_list_urls: &mut Vec<DashSegment>,
    segment_list_init: &mut Option<(String, Option<(u64, u64)>)>,
) -> Result<(), CoreError> {
    if !segment_list_urls.is_empty() {
        if let Some((init_u, init_r)) = segment_list_init.take() {
            rep.init_url = Some(init_u);
            rep.init_byte_range = init_r;
        }
        rep.segments = std::mem::take(segment_list_urls);
        return Ok(());
    }

    let base_prefix = url_dir_prefix(effective);

    if let Some(tmpl) = template {
        let mut rendered = String::with_capacity(64);
        if let Some(init_pattern) = &tmpl.initialization {
            let tokens = parse_dash_template(init_pattern);
            render_dash_template(
                &tokens,
                &rep.id,
                tmpl.start_number,
                0,
                rep.bandwidth,
                &mut rendered,
            );
            let url = resolve_dash_url(effective, base_prefix, &rendered)?;
            rep.init_url = Some(url);
        }

        if let Some(media_pattern) = &tmpl.media {
            let tokens = parse_dash_template(media_pattern);
            if !tmpl.timeline.is_empty() {
                let total_segs: usize = tmpl
                    .timeline
                    .iter()
                    .map(|e| {
                        if e.r >= 0 {
                            (e.r as usize).saturating_add(1)
                        } else {
                            1
                        }
                    })
                    .fold(0_usize, usize::saturating_add);
                rep.segments.reserve(total_segs.min(100_000));
                let mut current_time = tmpl.timeline[0].t.unwrap_or(0);
                let mut seg_num = tmpl.start_number;
                for entry in &tmpl.timeline {
                    if let Some(t) = entry.t {
                        current_time = t;
                    }
                    let repeat_count = if entry.r >= 0 {
                        (entry.r as u64) + 1
                    } else {
                        1
                    };
                    for _ in 0..repeat_count {
                        render_dash_template(
                            &tokens,
                            &rep.id,
                            seg_num,
                            current_time,
                            rep.bandwidth,
                            &mut rendered,
                        );
                        let url = resolve_dash_url(effective, base_prefix, &rendered)?;
                        rep.segments.push(DashSegment {
                            url,
                            byte_range: None,
                        });
                        current_time += entry.d;
                        seg_num += 1;
                    }
                }
            } else if let (Some(seg_dur), Some(total_dur)) =
                (tmpl.duration, manifest.duration_seconds)
            {
                let timescale = tmpl.timescale.max(1) as f64;
                let seg_secs = seg_dur as f64 / timescale;
                if seg_secs > 0.0 {
                    let count = ((total_dur / seg_secs).ceil() as u64).min(100_000);
                    rep.segments.reserve(count as usize);
                    for idx in 0..count {
                        let seg_num = tmpl.start_number + idx;
                        let seg_time = idx * seg_dur;
                        render_dash_template(
                            &tokens,
                            &rep.id,
                            seg_num,
                            seg_time,
                            rep.bandwidth,
                            &mut rendered,
                        );
                        let url = resolve_dash_url(effective, base_prefix, &rendered)?;
                        rep.segments.push(DashSegment {
                            url,
                            byte_range: None,
                        });
                    }
                }
            }
        }
        return Ok(());
    }

    // Fallback: single BaseURL representation
    if rep.segments.is_empty() && has_explicit_base {
        rep.segments.push(DashSegment {
            url: effective.to_string(),
            byte_range: None,
        });
    }

    Ok(())
}

enum DashTemplateToken<'a> {
    Literal(&'a str),
    RepresentationId,
    Number { zero_pad: usize },
    Time { zero_pad: usize },
    Bandwidth,
    Dollar,
}

fn parse_dash_template(pattern: &str) -> Vec<DashTemplateToken<'_>> {
    let mut tokens = Vec::new();
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut lit_start = 0;

    while i < bytes.len() {
        if bytes[i] == b'$'
            && let Some(close_rel) = pattern[i + 1..].find('$')
        {
            let inner = &pattern[i + 1..i + 1 + close_rel];
            let token = if inner.is_empty() {
                Some(DashTemplateToken::Dollar)
            } else if inner == "RepresentationID" {
                Some(DashTemplateToken::RepresentationId)
            } else if inner == "Number" {
                Some(DashTemplateToken::Number { zero_pad: 0 })
            } else if inner == "Time" {
                Some(DashTemplateToken::Time { zero_pad: 0 })
            } else if inner == "Bandwidth" {
                Some(DashTemplateToken::Bandwidth)
            } else if let Some(spec) = inner.strip_prefix("Number%") {
                Some(DashTemplateToken::Number {
                    zero_pad: parse_zero_pad(spec),
                })
            } else {
                inner
                    .strip_prefix("Time%")
                    .map(|spec| DashTemplateToken::Time {
                        zero_pad: parse_zero_pad(spec),
                    })
            };

            if let Some(tok) = token {
                if i > lit_start {
                    tokens.push(DashTemplateToken::Literal(&pattern[lit_start..i]));
                }
                tokens.push(tok);
                i += close_rel + 2;
                lit_start = i;
                continue;
            }
        }
        i += 1;
    }

    if lit_start < pattern.len() {
        tokens.push(DashTemplateToken::Literal(&pattern[lit_start..]));
    }
    tokens
}

fn parse_zero_pad(spec: &str) -> usize {
    if !spec.starts_with('0') {
        return 0;
    }
    spec.trim_end_matches('d')
        .trim_start_matches('0')
        .parse()
        .unwrap_or(0)
}

fn render_dash_template(
    tokens: &[DashTemplateToken<'_>],
    rep_id: &str,
    number: u64,
    time: u64,
    bandwidth: Option<u64>,
    buf: &mut String,
) {
    buf.clear();
    for tok in tokens {
        match *tok {
            DashTemplateToken::Literal(s) => buf.push_str(s),
            DashTemplateToken::RepresentationId => buf.push_str(rep_id),
            DashTemplateToken::Number { zero_pad } => {
                if zero_pad > 0 {
                    let _ = write!(buf, "{number:0>zero_pad$}");
                } else {
                    let _ = write!(buf, "{number}");
                }
            }
            DashTemplateToken::Time { zero_pad } => {
                if zero_pad > 0 {
                    let _ = write!(buf, "{time:0>zero_pad$}");
                } else {
                    let _ = write!(buf, "{time}");
                }
            }
            DashTemplateToken::Bandwidth => {
                let _ = write!(buf, "{}", bandwidth.unwrap_or(0));
            }
            DashTemplateToken::Dollar => buf.push('$'),
        }
    }
}

fn parse_mpd_attrs(e: &BytesStart<'_>, manifest: &mut DashManifest) {
    for attr in e.attributes().flatten() {
        let Ok(v) = std::str::from_utf8(attr.value.as_ref()) else {
            continue;
        };
        match attr.key.as_ref() {
            b"type" => manifest.is_live = v.eq_ignore_ascii_case("dynamic"),
            b"mediaPresentationDuration" => {
                manifest.duration_seconds = parse_iso8601_duration(v);
            }
            _ => {}
        }
    }
}

fn parse_adaptation_attrs(e: &BytesStart<'_>) -> AdaptationContext {
    let mut ctx = AdaptationContext::default();
    for attr in e.attributes().flatten() {
        let Ok(v) = std::str::from_utf8(attr.value.as_ref()) else {
            continue;
        };
        match attr.key.as_ref() {
            b"mimeType" => ctx.mime_type = Some(v.to_owned()),
            b"codecs" => ctx.codecs = Some(v.to_owned()),
            b"lang" => ctx.language = Some(v.to_owned()),
            _ => {}
        }
    }
    ctx
}

fn parse_rep_attrs(
    e: &BytesStart<'_>,
    adaptation: Option<&AdaptationContext>,
) -> DashRepresentation {
    let mut rep = DashRepresentation {
        language: adaptation.and_then(|a| a.language.clone()),
        ..Default::default()
    };
    for attr in e.attributes().flatten() {
        let Ok(v) = std::str::from_utf8(attr.value.as_ref()) else {
            continue;
        };
        match attr.key.as_ref() {
            b"id" => v.clone_into(&mut rep.id),
            b"mimeType" => rep.mime_type = Some(v.to_owned()),
            b"codecs" => rep.codecs = Some(v.to_owned()),
            b"bandwidth" => rep.bandwidth = v.parse().ok(),
            b"width" => rep.width = v.parse().ok(),
            b"height" => rep.height = v.parse().ok(),
            b"frameRate" => rep.fps = parse_fps(v),
            b"audioSamplingRate" => rep.audio_sampling_rate = v.parse().ok(),
            _ => {}
        }
    }
    if rep.mime_type.is_none() {
        rep.mime_type = adaptation.and_then(|a| a.mime_type.clone());
    }
    if rep.codecs.is_none() {
        rep.codecs = adaptation.and_then(|a| a.codecs.clone());
    }
    rep
}

fn parse_segment_template_attrs(e: &BytesStart<'_>) -> SegmentTemplate {
    let mut tmpl = SegmentTemplate {
        start_number: 1,
        timescale: 1,
        ..Default::default()
    };
    for attr in e.attributes().flatten() {
        let Ok(v) = std::str::from_utf8(attr.value.as_ref()) else {
            continue;
        };
        match attr.key.as_ref() {
            b"initialization" => tmpl.initialization = Some(v.to_owned()),
            b"media" => tmpl.media = Some(v.to_owned()),
            b"startNumber" => {
                if let Ok(n) = v.parse() {
                    tmpl.start_number = n;
                }
            }
            b"timescale" => {
                if let Ok(n) = v.parse() {
                    tmpl.timescale = n;
                }
            }
            b"duration" => tmpl.duration = v.parse().ok(),
            _ => {}
        }
    }
    tmpl
}

fn parse_timeline_s(elem: &BytesStart<'_>) -> Option<TimelineEntry> {
    let mut duration: Option<u64> = None;
    let mut start_time: Option<u64> = None;
    let mut repeat: i64 = 0;
    for attr in elem.attributes().flatten() {
        let Ok(val) = std::str::from_utf8(attr.value.as_ref()) else {
            continue;
        };
        match attr.key.as_ref() {
            b"d" => duration = val.parse::<u64>().ok(),
            b"t" => start_time = val.parse::<u64>().ok(),
            b"r" => {
                if let Ok(parsed) = val.parse::<i64>() {
                    repeat = parsed;
                }
            }
            _ => {}
        }
    }
    Some(TimelineEntry {
        t: start_time,
        d: duration?,
        r: repeat,
    })
}

fn parse_fps(s: &str) -> Option<f64> {
    if let Some((num, den)) = s.split_once('/') {
        let n: f64 = num.trim().parse().ok()?;
        let d: f64 = den.trim().parse().ok()?;
        if d > 0.0 { Some(n / d) } else { None }
    } else {
        s.trim().parse().ok()
    }
}

fn parse_range(s: &str) -> Option<(u64, u64)> {
    let (a, b) = s.trim().split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

#[must_use]
pub fn parse_iso8601_duration(s: &str) -> Option<f64> {
    let s = s.trim().strip_prefix("PT").or_else(|| {
        // Handle P0DT...
        s.trim().split_once('T').map(|(_, after_t)| after_t)
    })?;

    let mut total = 0.0_f64;
    let mut num_start = 0;
    for (idx, ch) in s.char_indices() {
        match ch {
            'H' | 'h' => {
                total += s[num_start..idx].parse::<f64>().ok()? * 3600.0;
                num_start = idx + 1;
            }
            'M' | 'm' => {
                total += s[num_start..idx].parse::<f64>().ok()? * 60.0;
                num_start = idx + 1;
            }
            'S' | 's' => {
                total += s[num_start..idx].parse::<f64>().ok()?;
                num_start = idx + 1;
            }
            _ => {}
        }
    }
    Some(total)
}

fn local_name(bytes: &[u8]) -> &str {
    let s = std::str::from_utf8(bytes).unwrap_or("");
    s.rsplit_once(':').map_or(s, |(_, local)| local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dash_segment_template_duration() {
        let mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD type="static" mediaPresentationDuration="PT12S">
  <Period>
    <AdaptationSet mimeType="video/mp4" codecs="avc1.640028">
      <SegmentTemplate initialization="init-$RepresentationID$.mp4" media="seg-$RepresentationID$-$Number%03d$.m4s" timescale="1000" duration="4000" startNumber="1"/>
      <Representation id="1080p" bandwidth="4000000" width="1920" height="1080" frameRate="60000/1001"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let parsed = parse_dash_mpd(mpd, "https://cdn.example.com/dash/stream.mpd").unwrap();
        assert!(!parsed.is_live);
        assert_eq!(parsed.duration_seconds, Some(12.0));
        assert_eq!(parsed.representations.len(), 1);
        let rep = &parsed.representations[0];
        assert_eq!(rep.id, "1080p");
        assert_eq!(
            rep.init_url.as_deref(),
            Some("https://cdn.example.com/dash/init-1080p.mp4")
        );
        assert_eq!(rep.segments.len(), 3);
        assert_eq!(
            rep.segments[0].url,
            "https://cdn.example.com/dash/seg-1080p-001.m4s"
        );
        assert_eq!(
            rep.segments[2].url,
            "https://cdn.example.com/dash/seg-1080p-003.m4s"
        );
    }

    #[test]
    fn parses_dash_segment_timeline() {
        let mpd = r#"<MPD type="static">
  <Period>
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <Representation id="audio_en" bandwidth="128000" codecs="mp4a.40.2">
        <SegmentTemplate initialization="init.m4a" media="chunk-$Time$.m4s" timescale="48000">
          <SegmentTimeline>
            <S t="0" d="96000" r="2"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let parsed = parse_dash_mpd(mpd, "https://example.com/live/manifest.mpd").unwrap();
        let rep = &parsed.representations[0];
        assert_eq!(rep.segments.len(), 3);
        assert_eq!(rep.segments[0].url, "https://example.com/live/chunk-0.m4s");
        assert_eq!(
            rep.segments[1].url,
            "https://example.com/live/chunk-96000.m4s"
        );
        assert_eq!(
            rep.segments[2].url,
            "https://example.com/live/chunk-192000.m4s"
        );
    }
}
