use crate::error::CoreError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistItemSpec {
    Single(isize),
    Slice {
        start: Option<isize>,
        end: Option<isize>,
        step: isize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistItems {
    specs: Vec<PlaylistItemSpec>,
}

impl PlaylistItems {
    pub fn parse(input: &str) -> Result<Self, CoreError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CoreError::InvalidPlaylistItems(
                "empty playlist-items specification".to_owned(),
            ));
        }

        let mut specs = Vec::new();
        for raw in trimmed.split(',') {
            let tok = raw.trim();
            if tok.is_empty() {
                continue;
            }
            if tok.contains(':') {
                specs.push(parse_colon_slice(tok)?);
            } else if let Some(dash_pos) = find_range_dash(tok) {
                let start_s = tok[..dash_pos].trim();
                let end_s = tok[dash_pos + 1..].trim();
                let start = if start_s.is_empty() {
                    None
                } else {
                    Some(parse_nonzero_index(start_s, tok)?)
                };
                let end = if end_s.is_empty() {
                    None
                } else {
                    Some(parse_nonzero_index(end_s, tok)?)
                };
                specs.push(PlaylistItemSpec::Slice {
                    start,
                    end,
                    step: 1,
                });
            } else {
                let idx = parse_nonzero_index(tok, tok)?;
                specs.push(PlaylistItemSpec::Single(idx));
            }
        }

        if specs.is_empty() {
            return Err(CoreError::InvalidPlaylistItems(format!(
                "no valid playlist items in '{input}'"
            )));
        }

        Ok(Self { specs })
    }

    #[must_use]
    pub fn select_indices(&self, total_len: usize) -> Vec<usize> {
        if total_len == 0 {
            return Vec::new();
        }
        let len_i = isize::try_from(total_len).unwrap_or(isize::MAX);
        let mut out = Vec::new();

        for spec in &self.specs {
            match *spec {
                PlaylistItemSpec::Single(idx) => {
                    if let Some(pos) = resolve_1based(idx, total_len) {
                        out.push(pos);
                    }
                }
                PlaylistItemSpec::Slice { start, end, step } => {
                    if step == 0 {
                        continue;
                    }
                    let default_start = if step > 0 { 1 } else { len_i };
                    let default_end = if step > 0 { len_i } else { 1 };
                    let raw_start = start.unwrap_or(default_start);
                    let raw_end = end.unwrap_or(default_end);

                    let s_pos = normalize_bound(raw_start, len_i);
                    let e_pos = normalize_bound(raw_end, len_i);

                    if step > 0 {
                        let lo = s_pos.max(0);
                        let hi = e_pos.min(len_i - 1);
                        let mut cur = lo;
                        while cur <= hi {
                            out.push(cur as usize);
                            cur = cur.saturating_add(step);
                        }
                    } else {
                        let hi = s_pos.min(len_i - 1);
                        let lo = e_pos.max(0);
                        let mut cur = hi;
                        while cur >= lo {
                            out.push(cur as usize);
                            cur = cur.saturating_add(step);
                        }
                    }
                }
            }
        }

        out
    }
}

fn find_range_dash(tok: &str) -> Option<usize> {
    // Skip leading '-' for negative start index (e.g. "-3--1" or "-3-")
    let bytes = tok.as_bytes();
    let search_from = usize::from(bytes.first() == Some(&b'-'));
    tok[search_from..].find('-').map(|rel| search_from + rel)
}

fn parse_colon_slice(tok: &str) -> Result<PlaylistItemSpec, CoreError> {
    let parts: Vec<&str> = tok.split(':').collect();
    if parts.len() > 3 {
        return Err(CoreError::InvalidPlaylistItems(format!(
            "too many ':' in slice '{tok}'"
        )));
    }
    let start = parse_opt_index(parts[0].trim(), tok)?;
    let end = parse_opt_index(parts[1].trim(), tok)?;
    let step = if parts.len() == 3 && !parts[2].trim().is_empty() {
        let s: isize = parts[2]
            .trim()
            .parse()
            .map_err(|_| CoreError::InvalidPlaylistItems(format!("invalid step in '{tok}'")))?;
        if s == 0 {
            return Err(CoreError::InvalidPlaylistItems(format!(
                "slice step cannot be 0 in '{tok}'"
            )));
        }
        s
    } else {
        1
    };

    Ok(PlaylistItemSpec::Slice { start, end, step })
}

fn parse_opt_index(s: &str, full: &str) -> Result<Option<isize>, CoreError> {
    if s.is_empty() {
        Ok(None)
    } else {
        parse_nonzero_index(s, full).map(Some)
    }
}

fn parse_nonzero_index(s: &str, full: &str) -> Result<isize, CoreError> {
    let val: isize = s.parse().map_err(|_| {
        CoreError::InvalidPlaylistItems(format!("invalid playlist index '{s}' in '{full}'"))
    })?;
    if val == 0 {
        return Err(CoreError::InvalidPlaylistItems(format!(
            "playlist indices are 1-based and cannot be 0 in '{full}'"
        )));
    }
    Ok(val)
}

fn resolve_1based(idx: isize, total_len: usize) -> Option<usize> {
    let pos = if idx > 0 {
        idx - 1
    } else {
        isize::try_from(total_len).unwrap_or(isize::MAX) + idx
    };
    if pos >= 0 && (pos as usize) < total_len {
        Some(pos as usize)
    } else {
        None
    }
}

fn normalize_bound(idx: isize, len_i: isize) -> isize {
    if idx > 0 { idx - 1 } else { len_i + idx }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn selects_single_ranges_and_steps() {
        let spec = PlaylistItems::parse("1,3,5-7").unwrap();
        assert_eq!(spec.select_indices(10), vec![0, 2, 4, 5, 6]);

        let sliced = PlaylistItems::parse("2:8:2").unwrap();
        assert_eq!(sliced.select_indices(10), vec![1, 3, 5, 7]);

        let tail = PlaylistItems::parse("-2:").unwrap();
        assert_eq!(tail.select_indices(5), vec![3, 4]);

        let rev = PlaylistItems::parse("4:1:-1").unwrap();
        assert_eq!(rev.select_indices(5), vec![3, 2, 1, 0]);
    }

    #[test]
    fn clamps_out_of_bounds_cleanly() {
        let spec = PlaylistItems::parse(":5,99").unwrap();
        assert_eq!(spec.select_indices(3), vec![0, 1, 2]);
    }

    proptest! {
        #[test]
        fn playlist_items_parser_never_panics(s in "\\PC*") {
            if let Ok(parsed) = PlaylistItems::parse(&s) {
                let _ = parsed.select_indices(20);
            }
        }
    }
}
