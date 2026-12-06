use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::CoreError;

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
    base_url: Option<String>,
    segment_template: Option<SegmentTemplate>,
}

pub fn parse_dash_mpd(xml: &str, base_url: &str) -> Result<DashManifest, CoreError> {
    let mpd_base = Url::parse(base_url).map_err(|e| {
        CoreError::ManifestParse(format!("invalid DASH base URL '{base_url}': {e}"))
    })?;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut manifest = DashManifest::default();
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();

    let mut mpd_base_url: Option<String> = None;
    let mut period_base_url: Option<String> = None;
    let mut period_template: Option<SegmentTemplate> = None;
    let mut adaptation: Option<AdaptationContext> = None;
    let mut current_rep: Option<DashRepresentation> = None;
    let mut rep_base_url: Option<String> = None;
    let mut rep_template: Option<SegmentTemplate> = None;
    let mut active_template: Option<SegmentTemplate> = None;
    let mut segment_list_urls: Vec<DashSegment> = Vec::new();
    let mut segment_list_init: Option<(String, Option<(u64, u64)>)> = None;
    let mut in_base_url = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = local_name(e.name().as_ref());
                stack.push(name.clone());
                match name.as_str() {
                    "MPD" => parse_mpd_attrs(e, &mut manifest),
                    "Period" => {
                        period_base_url = None;
                        period_template = None;
                    }
                    "AdaptationSet" => {
                        adaptation = Some(parse_adaptation_attrs(e));
                    }
                    "Representation" => {
                        current_rep = Some(parse_rep_attrs(e, adaptation.as_ref()));
                        rep_base_url = None;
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
                        handle_initialization(
                            e,
                            &stack,
                            &mpd_base,
                            mpd_base_url.as_deref(),
                            period_base_url.as_deref(),
                            adaptation.as_ref(),
                            rep_base_url.as_deref(),
                            &mut segment_list_init,
                            &mut current_rep,
                        )?;
                    }
                    "SegmentURL" => {
                        if let Some(media) = attr_str(e, b"media") {
                            let effective = effective_base(
                                &mpd_base,
                                mpd_base_url.as_deref(),
                                period_base_url.as_deref(),
                                adaptation.as_ref().and_then(|a| a.base_url.as_deref()),
                                rep_base_url.as_deref(),
                            )?;
                            let url = effective.join(&media).map(String::from).map_err(|err| {
                                CoreError::ManifestParse(format!(
                                    "invalid DASH SegmentURL '{media}': {err}"
                                ))
                            })?;
                            let byte_range =
                                attr_str(e, b"mediaRange").and_then(|r| parse_range(&r));
                            segment_list_urls.push(DashSegment { url, byte_range });
                        }
                    }
                    "BaseURL" => in_base_url = true,
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "MPD" => parse_mpd_attrs(e, &mut manifest),
                    "Representation" => {
                        let mut rep = parse_rep_attrs(e, adaptation.as_ref());
                        finalize_representation(
                            &mut rep,
                            &manifest,
                            &mpd_base,
                            mpd_base_url.as_deref(),
                            period_base_url.as_deref(),
                            adaptation.as_ref(),
                            None,
                            adaptation
                                .as_ref()
                                .and_then(|a| a.segment_template.as_ref())
                                .or(period_template.as_ref()),
                            &[],
                            None,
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
                        handle_initialization(
                            e,
                            &stack,
                            &mpd_base,
                            mpd_base_url.as_deref(),
                            period_base_url.as_deref(),
                            adaptation.as_ref(),
                            rep_base_url.as_deref(),
                            &mut segment_list_init,
                            &mut current_rep,
                        )?;
                    }
                    "SegmentURL" => {
                        if let Some(media) = attr_str(e, b"media") {
                            let effective = effective_base(
                                &mpd_base,
                                mpd_base_url.as_deref(),
                                period_base_url.as_deref(),
                                adaptation.as_ref().and_then(|a| a.base_url.as_deref()),
                                rep_base_url.as_deref(),
                            )?;
                            let url = effective.join(&media).map(String::from).map_err(|err| {
                                CoreError::ManifestParse(format!(
                                    "invalid DASH SegmentURL '{media}': {err}"
                                ))
                            })?;
                            let byte_range =
                                attr_str(e, b"mediaRange").and_then(|r| parse_range(&r));
                            segment_list_urls.push(DashSegment { url, byte_range });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref t)) => {
                if in_base_url {
                    let text = t
                        .unescape()
                        .map_err(|e| CoreError::ManifestParse(e.to_string()))?
                        .trim()
                        .to_owned();
                    if !text.is_empty() {
                        match stack.iter().nth_back(1).map(String::as_str) {
                            Some("MPD") => mpd_base_url = Some(text),
                            Some("Period") => period_base_url = Some(text),
                            Some("AdaptationSet") => {
                                if let Some(a) = adaptation.as_mut() {
                                    a.base_url = Some(text);
                                }
                            }
                            Some("Representation") => rep_base_url = Some(text),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let name = local_name(e.name().as_ref());
                match name.as_str() {
                    "BaseURL" => in_base_url = false,
                    "SegmentTemplate" => {
                        if let Some(tmpl) = active_template.take() {
                            let parent = stack.iter().nth_back(1).map(String::as_str);
                            match parent {
                                Some("Period") => period_template = Some(tmpl),
                                Some("AdaptationSet") => {
                                    if let Some(a) = adaptation.as_mut() {
                                        a.segment_template = Some(tmpl);
                                    }
                                }
                                Some("Representation") => rep_template = Some(tmpl),
                                _ => {}
                            }
                        }
                    }
                    "Representation" => {
                        if let Some(mut rep) = current_rep.take() {
                            finalize_representation(
                                &mut rep,
                                &manifest,
                                &mpd_base,
                                mpd_base_url.as_deref(),
                                period_base_url.as_deref(),
                                adaptation.as_ref(),
                                rep_base_url.as_deref(),
                                rep_template
                                    .as_ref()
                                    .or_else(|| {
                                        adaptation
                                            .as_ref()
                                            .and_then(|a| a.segment_template.as_ref())
                                    })
                                    .or(period_template.as_ref()),
                                &segment_list_urls,
                                segment_list_init.as_ref(),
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

#[allow(clippy::too_many_arguments)]
fn handle_initialization(
    e: &BytesStart<'_>,
    stack: &[String],
    mpd_base: &Url,
    mpd_base_url: Option<&str>,
    period_base_url: Option<&str>,
    adaptation: Option<&AdaptationContext>,
    rep_base_url: Option<&str>,
    segment_list_init: &mut Option<(String, Option<(u64, u64)>)>,
    current_rep: &mut Option<DashRepresentation>,
) -> Result<(), CoreError> {
    let range = attr_str(e, b"range").and_then(|r| parse_range(&r));
    let source = attr_str(e, b"sourceURL");
    let effective = effective_base(
        mpd_base,
        mpd_base_url,
        period_base_url,
        adaptation.and_then(|a| a.base_url.as_deref()),
        rep_base_url,
    )?;

    if stack.iter().any(|s| s == "SegmentList") {
        if let Some(src) = source {
            let url = effective
                .join(&src)
                .map(String::from)
                .map_err(|err| CoreError::ManifestParse(err.to_string()))?;
            *segment_list_init = Some((url, range));
        }
    } else if stack.iter().any(|s| s == "SegmentBase")
        && let Some(rep) = current_rep.as_mut()
    {
        if let Some(src) = source {
            let url = effective
                .join(&src)
                .map(String::from)
                .map_err(|err| CoreError::ManifestParse(err.to_string()))?;
            rep.init_url = Some(url);
        }
        rep.init_byte_range = range;
    }
    Ok(())
}

fn assign_template(
    stack: &[String],
    tmpl: SegmentTemplate,
    period_template: &mut Option<SegmentTemplate>,
    adaptation: &mut Option<AdaptationContext>,
    rep_template: &mut Option<SegmentTemplate>,
) {
    match stack.last().map(String::as_str) {
        Some("Period") => *period_template = Some(tmpl),
        Some("AdaptationSet") => {
            if let Some(a) = adaptation.as_mut() {
                a.segment_template = Some(tmpl);
            }
        }
        Some("Representation") => *rep_template = Some(tmpl),
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_representation(
    rep: &mut DashRepresentation,
    manifest: &DashManifest,
    mpd_base: &Url,
    mpd_base_url: Option<&str>,
    period_base_url: Option<&str>,
    adaptation: Option<&AdaptationContext>,
    rep_base_url: Option<&str>,
    template: Option<&SegmentTemplate>,
    segment_list_urls: &[DashSegment],
    segment_list_init: Option<&(String, Option<(u64, u64)>)>,
) -> Result<(), CoreError> {
    let effective = effective_base(
        mpd_base,
        mpd_base_url,
        period_base_url,
        adaptation.and_then(|a| a.base_url.as_deref()),
        rep_base_url,
    )?;

    if !segment_list_urls.is_empty() {
        if let Some((init_u, init_r)) = segment_list_init {
            rep.init_url = Some(init_u.clone());
            rep.init_byte_range = *init_r;
        }
        rep.segments = segment_list_urls.to_vec();
        return Ok(());
    }

    if let Some(tmpl) = template {
        if let Some(init_pattern) = &tmpl.initialization {
            let replaced =
                expand_template(init_pattern, &rep.id, tmpl.start_number, 0, rep.bandwidth);
            let url = effective
                .join(&replaced)
                .map(String::from)
                .map_err(|e| CoreError::ManifestParse(e.to_string()))?;
            rep.init_url = Some(url);
        }

        if let Some(media_pattern) = &tmpl.media {
            if !tmpl.timeline.is_empty() {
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
                        let replaced = expand_template(
                            media_pattern,
                            &rep.id,
                            seg_num,
                            current_time,
                            rep.bandwidth,
                        );
                        let url = effective
                            .join(&replaced)
                            .map(String::from)
                            .map_err(|e| CoreError::ManifestParse(e.to_string()))?;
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
                    let count = (total_dur / seg_secs).ceil() as u64;
                    for idx in 0..count.min(100_000) {
                        let seg_num = tmpl.start_number + idx;
                        let seg_time = idx * seg_dur;
                        let replaced = expand_template(
                            media_pattern,
                            &rep.id,
                            seg_num,
                            seg_time,
                            rep.bandwidth,
                        );
                        let url = effective
                            .join(&replaced)
                            .map(String::from)
                            .map_err(|e| CoreError::ManifestParse(e.to_string()))?;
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
    if rep.segments.is_empty()
        && (rep_base_url.is_some() || adaptation.and_then(|a| a.base_url.as_ref()).is_some())
    {
        rep.segments.push(DashSegment {
            url: effective.to_string(),
            byte_range: None,
        });
    }

    Ok(())
}

fn effective_base(
    mpd_base: &Url,
    mpd_base_url: Option<&str>,
    period_base_url: Option<&str>,
    adaptation_base_url: Option<&str>,
    rep_base_url: Option<&str>,
) -> Result<Url, CoreError> {
    let mut url = mpd_base.clone();
    for segment in [
        mpd_base_url,
        period_base_url,
        adaptation_base_url,
        rep_base_url,
    ]
    .into_iter()
    .flatten()
    {
        url = url.join(segment).map_err(|e| {
            CoreError::ManifestParse(format!("invalid DASH BaseURL '{segment}': {e}"))
        })?;
    }
    Ok(url)
}

fn expand_template(
    pattern: &str,
    rep_id: &str,
    number: u64,
    time: u64,
    bandwidth: Option<u64>,
) -> String {
    let mut out = pattern
        .replace("$RepresentationID$", rep_id)
        .replace("$Number$", &number.to_string())
        .replace("$Time$", &time.to_string())
        .replace("$Bandwidth$", &bandwidth.unwrap_or(0).to_string());

    // Handle formatted placeholders like $Number%05d$ or $Time%06d$
    out = replace_formatted_var(&out, "Number", number);
    out = replace_formatted_var(&out, "Time", time);
    out.replace("$$", "$")
}

fn replace_formatted_var(input: &str, var_name: &str, val: u64) -> String {
    let prefix = format!("${var_name}%");
    let mut current = input.to_owned();
    while let Some(start) = current.find(&prefix) {
        let after_prefix = &current[start + prefix.len()..];
        let Some(end_rel) = after_prefix.find('$') else {
            break;
        };
        let spec = &after_prefix[..end_rel];
        let width: usize = spec
            .trim_end_matches('d')
            .trim_start_matches('0')
            .parse()
            .unwrap_or(0);
        let formatted = if spec.starts_with('0') && width > 0 {
            format!("{val:0>width$}")
        } else {
            val.to_string()
        };
        let end = start + prefix.len() + end_rel + 1;
        current.replace_range(start..end, &formatted);
    }
    current
}

fn parse_mpd_attrs(e: &BytesStart<'_>, manifest: &mut DashManifest) {
    if let Some(t) = attr_str(e, b"type") {
        manifest.is_live = t.eq_ignore_ascii_case("dynamic");
    }
    if let Some(dur) = attr_str(e, b"mediaPresentationDuration") {
        manifest.duration_seconds = parse_iso8601_duration(&dur);
    }
}

fn parse_adaptation_attrs(e: &BytesStart<'_>) -> AdaptationContext {
    AdaptationContext {
        mime_type: attr_str(e, b"mimeType"),
        codecs: attr_str(e, b"codecs"),
        language: attr_str(e, b"lang"),
        base_url: None,
        segment_template: None,
    }
}

fn parse_rep_attrs(
    e: &BytesStart<'_>,
    adaptation: Option<&AdaptationContext>,
) -> DashRepresentation {
    DashRepresentation {
        id: attr_str(e, b"id").unwrap_or_default(),
        mime_type: attr_str(e, b"mimeType")
            .or_else(|| adaptation.and_then(|a| a.mime_type.clone())),
        codecs: attr_str(e, b"codecs").or_else(|| adaptation.and_then(|a| a.codecs.clone())),
        bandwidth: attr_str(e, b"bandwidth").and_then(|v| v.parse().ok()),
        width: attr_str(e, b"width").and_then(|v| v.parse().ok()),
        height: attr_str(e, b"height").and_then(|v| v.parse().ok()),
        fps: attr_str(e, b"frameRate").and_then(|v| parse_fps(&v)),
        audio_sampling_rate: attr_str(e, b"audioSamplingRate").and_then(|v| v.parse().ok()),
        language: adaptation.and_then(|a| a.language.clone()),
        init_url: None,
        init_byte_range: None,
        segments: Vec::new(),
    }
}

fn parse_segment_template_attrs(e: &BytesStart<'_>) -> SegmentTemplate {
    SegmentTemplate {
        initialization: attr_str(e, b"initialization"),
        media: attr_str(e, b"media"),
        start_number: attr_str(e, b"startNumber")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        timescale: attr_str(e, b"timescale")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        duration: attr_str(e, b"duration").and_then(|v| v.parse().ok()),
        timeline: Vec::new(),
    }
}

fn parse_timeline_s(e: &BytesStart<'_>) -> Option<TimelineEntry> {
    let d = attr_str(e, b"d")?.parse::<u64>().ok()?;
    let t = attr_str(e, b"t").and_then(|v| v.parse::<u64>().ok());
    let r = attr_str(e, b"r")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    Some(TimelineEntry { t, d, r })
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

fn attr_str(e: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == key {
            return String::from_utf8(attr.value.to_vec()).ok();
        }
    }
    None
}

fn local_name(bytes: &[u8]) -> String {
    let s = std::str::from_utf8(bytes).unwrap_or("");
    s.rsplit_once(':').map_or(s, |(_, local)| local).to_owned()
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
