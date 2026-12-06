use std::sync::{Arc, Mutex};

use indicatif::{ProgressBar, ProgressStyle};
use serde_json::json;
use ytdlprs_core::{Format, MediaInfo};
use ytdlprs_download::{ProgressCallback, ProgressEvent};

pub fn parse_rate(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty rate limit".to_owned());
    }
    let lower = s.to_ascii_lowercase();
    let (num_s, mult) = if let Some(n) = lower
        .strip_suffix("gib")
        .or_else(|| lower.strip_suffix("gb"))
    {
        (n, 1_073_741_824.0)
    } else if let Some(n) = lower
        .strip_suffix("mib")
        .or_else(|| lower.strip_suffix("mb"))
    {
        (n, 1_048_576.0)
    } else if let Some(n) = lower
        .strip_suffix("kib")
        .or_else(|| lower.strip_suffix("kb"))
    {
        (n, 1024.0)
    } else if let Some(n) = lower.strip_suffix('g') {
        (n, 1_073_741_824.0)
    } else if let Some(n) = lower.strip_suffix('m') {
        (n, 1_048_576.0)
    } else if let Some(n) = lower.strip_suffix('k') {
        (n, 1024.0)
    } else if let Some(n) = lower.strip_suffix('b') {
        (n, 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let val: f64 = num_s
        .trim()
        .parse()
        .map_err(|_| format!("invalid rate limit '{raw}'"))?;
    if !val.is_finite() || val <= 0.0 {
        return Err(format!("rate limit must be positive: '{raw}'"));
    }
    Ok((val * mult) as u64)
}

pub fn print_format_table(info: &MediaInfo) {
    println!("[info] Available formats for {} ({}):", info.id, info.title);
    println!(
        "{:<12} {:<6} {:<11} {:>5} {:>10} {:<16} {:<14} {:<14} ACODEC / NOTE",
        "ID", "EXT", "RESOLUTION", "FPS", "FILESIZE", "TBR", "PROTO", "VCODEC"
    );
    println!("{}", "-".repeat(100));

    for f in &info.formats {
        println!("{}", format_row(f));
    }
}

fn format_row(f: &Format) -> String {
    let fps = f.fps.map_or_else(|| "-".to_owned(), |v| format!("{v:.0}"));
    let size = f
        .effective_filesize()
        .map_or_else(|| "~".to_owned(), format_bytes);
    let tbr = f
        .effective_tbr()
        .map_or_else(|| "-".to_owned(), |v| format!("{v:.0}k"));
    let vcodec = f.vcodec.as_deref().unwrap_or("-");
    let acodec = f.acodec.as_deref().unwrap_or("-");
    let note = f.format_note.as_deref().unwrap_or("");
    let tail = if note.is_empty() {
        acodec.to_owned()
    } else {
        format!("{acodec} ({note})")
    };

    format!(
        "{:<12} {:<6} {:<11} {:>5} {:>10} {:<16} {:<14} {:<14} {}",
        truncate(&f.format_id, 12),
        truncate(&f.ext, 6),
        truncate(&f.resolution_str(), 11),
        fps,
        size,
        tbr,
        truncate(f.protocol.as_str(), 14),
        truncate(vcodec, 14),
        tail
    )
}

fn format_bytes(b: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let bf = b as f64;
    if bf >= GIB {
        format!("{:.2}GiB", bf / GIB)
    } else if bf >= MIB {
        format!("{:.2}MiB", bf / MIB)
    } else if bf >= KIB {
        format!("{:.1}KiB", bf / KIB)
    } else {
        format!("{b}B")
    }
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_owned()
    } else {
        s.chars().take(max_len).collect()
    }
}

pub fn make_progress_callback(
    quiet: bool,
    no_progress: bool,
    progress_json: bool,
) -> Option<ProgressCallback> {
    if progress_json {
        return Some(Arc::new(|ev: ProgressEvent| {
            let payload = match ev {
                ProgressEvent::Started {
                    label,
                    total_bytes,
                    total_fragments,
                } => json!({
                    "event": "started",
                    "label": label,
                    "total_bytes": total_bytes,
                    "total_fragments": total_fragments,
                }),
                ProgressEvent::Progress {
                    label,
                    downloaded_bytes,
                    total_bytes,
                    fragments_done,
                    fragments_total,
                    speed_bps,
                } => json!({
                    "event": "progress",
                    "label": label,
                    "downloaded_bytes": downloaded_bytes,
                    "total_bytes": total_bytes,
                    "fragments_done": fragments_done,
                    "fragments_total": fragments_total,
                    "speed_bps": speed_bps,
                }),
                ProgressEvent::FragmentCompleted {
                    label,
                    index,
                    total,
                } => json!({
                    "event": "fragment",
                    "label": label,
                    "index": index,
                    "total": total,
                }),
                ProgressEvent::Merging { label } => json!({
                    "event": "merging",
                    "label": label,
                }),
                ProgressEvent::Finished {
                    label,
                    total_bytes,
                    elapsed_secs,
                } => json!({
                    "event": "finished",
                    "label": label,
                    "total_bytes": total_bytes,
                    "elapsed_secs": elapsed_secs,
                }),
            };
            println!("{payload}");
        }));
    }

    if quiet || no_progress {
        return None;
    }

    let bar_slot: Arc<Mutex<Option<ProgressBar>>> = Arc::new(Mutex::new(None));
    Some(Arc::new(move |ev: ProgressEvent| {
        let mut guard = bar_slot.lock().expect("progress mutex");
        match ev {
            ProgressEvent::Started {
                label,
                total_bytes,
                total_fragments,
            } => {
                let pb = if let Some(total) = total_bytes {
                    let b = ProgressBar::new(total);
                    b.set_style(
                        ProgressStyle::with_template(
                            "{msg} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta})",
                        )
                        .expect("valid template")
                        .progress_chars("=> "),
                    );
                    b
                } else if let Some(frags) = total_fragments {
                    let b = ProgressBar::new(frags as u64);
                    b.set_style(
                        ProgressStyle::with_template(
                            "{msg} [{bar:30.cyan/blue}] {pos}/{len} frags ({elapsed_precise})",
                        )
                        .expect("valid template")
                        .progress_chars("=> "),
                    );
                    b
                } else {
                    let b = ProgressBar::new_spinner();
                    b.set_style(
                        ProgressStyle::with_template("{spinner} {msg} {bytes} ({bytes_per_sec})")
                            .expect("valid template"),
                    );
                    b
                };
                pb.set_message(label);
                *guard = Some(pb);
            }
            ProgressEvent::Progress {
                downloaded_bytes,
                total_bytes,
                fragments_done,
                fragments_total,
                ..
            } => {
                if let Some(pb) = guard.as_ref() {
                    if total_bytes.is_some() {
                        pb.set_position(downloaded_bytes);
                    } else if fragments_total.is_some() {
                        pb.set_position(fragments_done);
                    } else {
                        pb.set_position(downloaded_bytes);
                    }
                }
            }
            ProgressEvent::FragmentCompleted { .. } => {}
            ProgressEvent::Merging { label } => {
                if let Some(pb) = guard.as_ref() {
                    pb.set_message(format!("merging {label}"));
                }
            }
            ProgressEvent::Finished {
                label,
                total_bytes,
                elapsed_secs,
            } => {
                if let Some(pb) = guard.take() {
                    pb.finish_with_message(format!(
                        "{label} done ({} in {:.2}s)",
                        format_bytes(total_bytes),
                        elapsed_secs
                    ));
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_human_rates() {
        assert_eq!(parse_rate("50K").unwrap(), 51_200);
        assert_eq!(parse_rate("2M").unwrap(), 2_097_152);
        assert_eq!(parse_rate("1.5MiB").unwrap(), 1_572_864);
        assert!(parse_rate("0").is_err());
    }
}
