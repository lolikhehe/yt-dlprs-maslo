use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::PostError;

#[derive(Debug, Clone)]
struct BoxHeader {
    offset: u64,
    size: u64,
    header_size: u64,
    kind: [u8; 4],
}

impl BoxHeader {
    fn payload_offset(&self) -> u64 {
        self.offset + self.header_size
    }

    fn payload_len(&self) -> u64 {
        self.size.saturating_sub(self.header_size)
    }
}

#[derive(Debug, Clone)]
struct MdatSegment {
    src_payload_offset: u64,
    len: u64,
    out_payload_offset: u64,
}

#[derive(Debug, Clone)]
enum Mp4Node {
    Container {
        kind: [u8; 4],
        children: Vec<Mp4Node>,
    },
    Leaf {
        kind: [u8; 4],
        payload: Vec<u8>,
    },
}

impl Mp4Node {
    fn kind(&self) -> [u8; 4] {
        match self {
            Self::Container { kind, .. } | Self::Leaf { kind, .. } => *kind,
        }
    }

    fn encoded_len(&self) -> u64 {
        let payload_len: u64 = match self {
            Self::Leaf { payload, .. } => payload.len() as u64,
            Self::Container { children, .. } => children.iter().map(Self::encoded_len).sum(),
        };
        let total = 8_u64.saturating_add(payload_len);
        if total > u64::from(u32::MAX) {
            16_u64.saturating_add(payload_len)
        } else {
            total
        }
    }

    fn write_to<W: Write>(&self, w: &mut W) -> Result<(), PostError> {
        let payload_len: u64 = match self {
            Self::Leaf { payload, .. } => payload.len() as u64,
            Self::Container { children, .. } => children.iter().map(Self::encoded_len).sum(),
        };
        let total_small = 8_u64.saturating_add(payload_len);
        if let Ok(total32) = u32::try_from(total_small) {
            w.write_all(&total32.to_be_bytes())?;
            w.write_all(&self.kind())?;
        } else {
            let total_large = 16_u64.saturating_add(payload_len);
            w.write_all(&1_u32.to_be_bytes())?;
            w.write_all(&self.kind())?;
            w.write_all(&total_large.to_be_bytes())?;
        }

        match self {
            Self::Leaf { payload, .. } => w.write_all(payload)?,
            Self::Container { children, .. } => {
                for child in children {
                    child.write_to(w)?;
                }
            }
        }
        Ok(())
    }
}

/// Losslessly mux a video-only MP4 and an audio-only MP4/M4A into a single fast-start MP4 file
/// in pure Rust (2-pass `stco`/`co64` + `tkhd`/`mvhd` rewriting, streaming `mdat` copy).
///
/// Fragmented MP4 inputs (`mvex`/`moof`) return `PostError::UnsupportedNativeMux`.
pub fn mux_mp4_tracks(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<(), PostError> {
    let mut v_file = BufReader::new(File::open(video_path)?);
    let mut a_file = BufReader::new(File::open(audio_path)?);

    let v_len = v_file.seek(SeekFrom::End(0))?;
    let a_len = a_file.seek(SeekFrom::End(0))?;

    let v_boxes = scan_top_level_boxes(&mut v_file, v_len)?;
    let a_boxes = scan_top_level_boxes(&mut a_file, a_len)?;

    reject_fragmented(&v_boxes, "video")?;
    reject_fragmented(&a_boxes, "audio")?;

    let v_moov_hdr = find_box(&v_boxes, *b"moov")
        .ok_or_else(|| PostError::InvalidContainer("video MP4 missing 'moov' box".into()))?;
    let a_moov_hdr = find_box(&a_boxes, *b"moov")
        .ok_or_else(|| PostError::InvalidContainer("audio MP4 missing 'moov' box".into()))?;

    let v_moov_bytes = read_box_payload(&mut v_file, v_moov_hdr)?;
    let a_moov_bytes = read_box_payload(&mut a_file, a_moov_hdr)?;

    let v_moov = parse_container_tree(*b"moov", &v_moov_bytes)?;
    let a_moov = parse_container_tree(*b"moov", &a_moov_bytes)?;

    if has_child_box(&v_moov, *b"mvex") || has_child_box(&a_moov, *b"mvex") {
        return Err(PostError::UnsupportedNativeMux(
            "fragmented MP4 ('mvex') requires ffmpeg fallback".into(),
        ));
    }

    let ftyp_node = if let Some(ftyp_hdr) = find_box(&v_boxes, *b"ftyp") {
        Mp4Node::Leaf {
            kind: *b"ftyp",
            payload: read_box_payload(&mut v_file, ftyp_hdr)?,
        }
    } else {
        default_ftyp_node()
    };

    let mut mvhd_node = find_child_node(&v_moov, *b"mvhd")
        .cloned()
        .ok_or_else(|| PostError::InvalidContainer("video 'moov' missing 'mvhd'".into()))?;
    let a_mvhd_node = find_child_node(&a_moov, *b"mvhd");

    let mut video_trak = select_track_by_handler(&v_moov, *b"vide")
        .or_else(|| find_child_node(&v_moov, *b"trak"))
        .cloned()
        .ok_or_else(|| PostError::InvalidContainer("video 'moov' has no 'trak'".into()))?;

    let mut audio_trak = select_track_by_handler(&a_moov, *b"soun")
        .or_else(|| find_child_node(&a_moov, *b"trak"))
        .cloned()
        .ok_or_else(|| PostError::InvalidContainer("audio 'moov' has no 'trak'".into()))?;

    set_tkhd_track_id(&mut video_trak, 1)?;
    set_tkhd_track_id(&mut audio_trak, 2)?;
    update_mvhd_header(&mut mvhd_node, a_mvhd_node, 3)?;

    let mut v_mdats = collect_mdat_segments(&v_boxes)?;
    let mut a_mdats = collect_mdat_segments(&a_boxes)?;
    if v_mdats.is_empty() || a_mdats.is_empty() {
        return Err(PostError::InvalidContainer(
            "input MP4 missing 'mdat' media payload".into(),
        ));
    }

    let v_mdat_total: u64 = v_mdats.iter().map(|s| s.len).sum();
    let a_mdat_total: u64 = a_mdats.iter().map(|s| s.len).sum();
    let total_mdat_payload = v_mdat_total.saturating_add(a_mdat_total);
    let mdat_header_len: u64 = if total_mdat_payload.saturating_add(8) > u64::from(u32::MAX) {
        16
    } else {
        8
    };

    // Pass 1: determine whether output offsets exceed 32-bit `stco` range and normalize chunk tables
    let tentative_moov = Mp4Node::Container {
        kind: *b"moov",
        children: vec![mvhd_node.clone(), video_trak.clone(), audio_trak.clone()],
    };
    let est_total_bytes = ftyp_node
        .encoded_len()
        .saturating_add(tentative_moov.encoded_len())
        .saturating_add(mdat_header_len)
        .saturating_add(total_mdat_payload);

    if est_total_bytes > u64::from(u32::MAX) {
        upgrade_stco_to_co64(&mut video_trak)?;
        upgrade_stco_to_co64(&mut audio_trak)?;
    }

    // Recompute exact `moov` size now that chunk table widths (stco vs co64) are locked
    let prelim_moov = Mp4Node::Container {
        kind: *b"moov",
        children: vec![mvhd_node.clone(), video_trak.clone(), audio_trak.clone()],
    };
    let ftyp_len = ftyp_node.encoded_len();
    let moov_len = prelim_moov.encoded_len();
    let mdat_data_start = ftyp_len
        .saturating_add(moov_len)
        .saturating_add(mdat_header_len);

    let mut cursor = mdat_data_start;
    for seg in &mut v_mdats {
        seg.out_payload_offset = cursor;
        cursor = cursor.saturating_add(seg.len);
    }
    for seg in &mut a_mdats {
        seg.out_payload_offset = cursor;
        cursor = cursor.saturating_add(seg.len);
    }

    // Pass 2: rewrite exact chunk offsets in video & audio `stco`/`co64`
    rewrite_chunk_offsets(&mut video_trak, &v_mdats)?;
    rewrite_chunk_offsets(&mut audio_trak, &a_mdats)?;

    let final_moov = Mp4Node::Container {
        kind: *b"moov",
        children: vec![mvhd_node, video_trak, audio_trak],
    };
    debug_assert_eq!(final_moov.encoded_len(), moov_len);

    // Write output atomically via temp path or directly to output_path
    let mut out = BufWriter::with_capacity(64 * 1024, File::create(output_path)?);
    ftyp_node.write_to(&mut out)?;
    final_moov.write_to(&mut out)?;

    if mdat_header_len == 8 {
        let mdat_total = 8_u64.saturating_add(total_mdat_payload) as u32;
        out.write_all(&mdat_total.to_be_bytes())?;
        out.write_all(b"mdat")?;
    } else {
        let mdat_total = 16_u64.saturating_add(total_mdat_payload);
        out.write_all(&1_u32.to_be_bytes())?;
        out.write_all(b"mdat")?;
        out.write_all(&mdat_total.to_be_bytes())?;
    }

    for seg in &v_mdats {
        copy_file_slice(&mut v_file, seg.src_payload_offset, seg.len, &mut out)?;
    }
    for seg in &a_mdats {
        copy_file_slice(&mut a_file, seg.src_payload_offset, seg.len, &mut out)?;
    }
    out.flush()?;
    Ok(())
}

fn copy_file_slice<R: Read + Seek, W: Write>(
    src: &mut R,
    offset: u64,
    len: u64,
    dst: &mut W,
) -> Result<(), PostError> {
    src.seek(SeekFrom::Start(offset))?;
    let mut limited = src.take(len);
    let copied = std::io::copy(&mut limited, dst)?;
    if copied != len {
        return Err(PostError::InvalidContainer(format!(
            "unexpected EOF copying MP4 mdat slice (expected {len} bytes, copied {copied})"
        )));
    }
    Ok(())
}

fn scan_top_level_boxes<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> Result<Vec<BoxHeader>, PostError> {
    let mut boxes = Vec::new();
    let mut offset = 0_u64;
    while offset < file_len {
        if file_len - offset < 8 {
            return Err(PostError::InvalidContainer(
                "truncated MP4 box header at EOF".into(),
            ));
        }
        reader.seek(SeekFrom::Start(offset))?;
        let mut hdr = [0_u8; 8];
        reader.read_exact(&mut hdr)?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (size, header_size) = if size32 == 1 {
            if file_len - offset < 16 {
                return Err(PostError::InvalidContainer(
                    "truncated 64-bit MP4 box header".into(),
                ));
            }
            let mut ext = [0_u8; 8];
            reader.read_exact(&mut ext)?;
            (u64::from_be_bytes(ext), 16_u64)
        } else if size32 == 0 {
            (file_len - offset, 8_u64)
        } else {
            (u64::from(size32), 8_u64)
        };

        if size < header_size || offset.saturating_add(size) > file_len {
            return Err(PostError::InvalidContainer(format!(
                "corrupt MP4 box '{}' size {size} at offset {offset}",
                String::from_utf8_lossy(&kind)
            )));
        }

        boxes.push(BoxHeader {
            offset,
            size,
            header_size,
            kind,
        });
        offset = offset.saturating_add(size);
    }
    Ok(boxes)
}

fn reject_fragmented(boxes: &[BoxHeader], role: &str) -> Result<(), PostError> {
    if boxes.iter().any(|b| &b.kind == b"moof") {
        return Err(PostError::UnsupportedNativeMux(format!(
            "fragmented {role} MP4 ('moof') requires ffmpeg fallback"
        )));
    }
    Ok(())
}

fn find_box(boxes: &[BoxHeader], kind: [u8; 4]) -> Option<&BoxHeader> {
    boxes.iter().find(|b| b.kind == kind)
}

fn read_box_payload<R: Read + Seek>(reader: &mut R, hdr: &BoxHeader) -> Result<Vec<u8>, PostError> {
    let len = usize::try_from(hdr.payload_len()).map_err(|_| {
        PostError::InvalidContainer("MP4 metadata box exceeds addressable size".into())
    })?;
    if len > 128 * 1024 * 1024 {
        return Err(PostError::InvalidContainer(
            "MP4 metadata box exceeds 128 MiB safety limit".into(),
        ));
    }
    reader.seek(SeekFrom::Start(hdr.payload_offset()))?;
    let mut buf = vec![0_u8; len];
    reader.read_exact(&mut buf)?;
    Ok(buf)
}

fn parse_container_tree(kind: [u8; 4], bytes: &[u8]) -> Result<Mp4Node, PostError> {
    let mut children = Vec::new();
    let mut pos = 0_usize;
    while pos < bytes.len() {
        if bytes.len() - pos < 8 {
            return Err(PostError::InvalidContainer(
                "truncated child MP4 box".into(),
            ));
        }
        let size32 =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        let child_kind = [
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ];
        let (size, hdr_len) = if size32 == 1 {
            if bytes.len() - pos < 16 {
                return Err(PostError::InvalidContainer(
                    "truncated extended child MP4 box".into(),
                ));
            }
            let s64 = u64::from_be_bytes([
                bytes[pos + 8],
                bytes[pos + 9],
                bytes[pos + 10],
                bytes[pos + 11],
                bytes[pos + 12],
                bytes[pos + 13],
                bytes[pos + 14],
                bytes[pos + 15],
            ]);
            let s = usize::try_from(s64)
                .map_err(|_| PostError::InvalidContainer("child box too large".into()))?;
            (s, 16_usize)
        } else if size32 == 0 {
            (bytes.len() - pos, 8_usize)
        } else {
            (size32 as usize, 8_usize)
        };

        if size < hdr_len || pos + size > bytes.len() {
            return Err(PostError::InvalidContainer(format!(
                "invalid child box '{}' bounds",
                String::from_utf8_lossy(&child_kind)
            )));
        }
        let payload = &bytes[pos + hdr_len..pos + size];
        let node = if is_container_box(child_kind) {
            parse_container_tree(child_kind, payload)?
        } else {
            Mp4Node::Leaf {
                kind: child_kind,
                payload: payload.to_vec(),
            }
        };
        children.push(node);
        pos += size;
    }
    Ok(Mp4Node::Container { kind, children })
}

fn is_container_box(kind: [u8; 4]) -> bool {
    matches!(
        &kind,
        b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"mvex" | b"udta"
    )
}

fn has_child_box(node: &Mp4Node, target: [u8; 4]) -> bool {
    match node {
        Mp4Node::Leaf { kind, .. } => *kind == target,
        Mp4Node::Container { kind, children } => {
            *kind == target || children.iter().any(|c| has_child_box(c, target))
        }
    }
}

fn find_child_node(node: &Mp4Node, target: [u8; 4]) -> Option<&Mp4Node> {
    match node {
        Mp4Node::Container { children, .. } => children.iter().find(|c| c.kind() == target),
        Mp4Node::Leaf { .. } => None,
    }
}

fn select_track_by_handler(moov: &Mp4Node, handler: [u8; 4]) -> Option<&Mp4Node> {
    let Mp4Node::Container { children, .. } = moov else {
        return None;
    };
    for child in children {
        if child.kind() == *b"trak"
            && let Some(mdia) = find_child_node(child, *b"mdia")
            && let Some(Mp4Node::Leaf { payload, .. }) = find_child_node(mdia, *b"hdlr")
            && payload.len() >= 12
            && payload[8..12] == handler
        {
            return Some(child);
        }
    }
    None
}

fn set_tkhd_track_id(trak: &mut Mp4Node, track_id: u32) -> Result<(), PostError> {
    let Mp4Node::Container { children, .. } = trak else {
        return Err(PostError::InvalidContainer(
            "expected 'trak' container".into(),
        ));
    };
    let Some(Mp4Node::Leaf { payload, .. }) = children.iter_mut().find(|c| c.kind() == *b"tkhd")
    else {
        return Err(PostError::InvalidContainer("'trak' missing 'tkhd'".into()));
    };
    if payload.is_empty() {
        return Err(PostError::InvalidContainer("empty 'tkhd' box".into()));
    }
    let version = payload[0];
    let id_offset = if version == 1 { 20 } else { 12 };
    if payload.len() < id_offset + 4 {
        return Err(PostError::InvalidContainer("truncated 'tkhd' box".into()));
    }
    payload[id_offset..id_offset + 4].copy_from_slice(&track_id.to_be_bytes());
    Ok(())
}

fn update_mvhd_header(
    v_mvhd: &mut Mp4Node,
    a_mvhd: Option<&Mp4Node>,
    next_track_id: u32,
) -> Result<(), PostError> {
    let Mp4Node::Leaf { payload, .. } = v_mvhd else {
        return Err(PostError::InvalidContainer("expected 'mvhd' leaf".into()));
    };
    if payload.len() < 20 {
        return Err(PostError::InvalidContainer("truncated 'mvhd' box".into()));
    }

    if let Some((v_scale, v_dur)) = read_mvhd_duration(payload)
        && let Some(Mp4Node::Leaf {
            payload: a_payload, ..
        }) = a_mvhd
        && let Some((a_scale, a_dur)) = read_mvhd_duration(a_payload)
        && v_scale > 0
        && a_scale > 0
    {
        let a_scaled = (u128::from(a_dur) * u128::from(v_scale)) / u128::from(a_scale);
        let max_dur = u128::from(v_dur).max(a_scaled);
        write_mvhd_duration(payload, max_dur);
    }

    if payload.len() >= 4 {
        let len = payload.len();
        payload[len - 4..len].copy_from_slice(&next_track_id.to_be_bytes());
    }
    Ok(())
}

fn read_mvhd_duration(payload: &[u8]) -> Option<(u32, u64)> {
    let version = *payload.first()?;
    if version == 0 && payload.len() >= 20 {
        let scale = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
        let dur = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
        Some((scale, u64::from(dur)))
    } else if version == 1 && payload.len() >= 32 {
        let scale = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
        let dur = u64::from_be_bytes([
            payload[24],
            payload[25],
            payload[26],
            payload[27],
            payload[28],
            payload[29],
            payload[30],
            payload[31],
        ]);
        Some((scale, dur))
    } else {
        None
    }
}

fn write_mvhd_duration(payload: &mut [u8], dur: u128) {
    if payload[0] == 0 && payload.len() >= 20 {
        let clamped = u32::try_from(dur).unwrap_or(u32::MAX);
        payload[16..20].copy_from_slice(&clamped.to_be_bytes());
    } else if payload[0] == 1 && payload.len() >= 32 {
        let clamped = u64::try_from(dur).unwrap_or(u64::MAX);
        payload[24..32].copy_from_slice(&clamped.to_be_bytes());
    }
}

fn collect_mdat_segments(boxes: &[BoxHeader]) -> Result<Vec<MdatSegment>, PostError> {
    let mut segs = Vec::new();
    for b in boxes {
        if &b.kind == b"mdat" {
            let len = b.payload_len();
            if len == 0 {
                return Err(PostError::InvalidContainer("empty 'mdat' box".into()));
            }
            segs.push(MdatSegment {
                src_payload_offset: b.payload_offset(),
                len,
                out_payload_offset: 0,
            });
        }
    }
    Ok(segs)
}

fn upgrade_stco_to_co64(node: &mut Mp4Node) -> Result<(), PostError> {
    match node {
        Mp4Node::Container { children, .. } => {
            for c in children {
                upgrade_stco_to_co64(c)?;
            }
        }
        Mp4Node::Leaf { kind, payload } => {
            if kind == b"stco" {
                if payload.len() < 8 {
                    return Err(PostError::InvalidContainer("truncated 'stco' box".into()));
                }
                let count =
                    u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                if payload.len() < 8 + count * 4 {
                    return Err(PostError::InvalidContainer(
                        "corrupt 'stco' entry count".into(),
                    ));
                }
                let mut new_payload = Vec::with_capacity(8 + count * 8);
                new_payload.extend_from_slice(&payload[..8]);
                for i in 0..count {
                    let base = 8 + i * 4;
                    let off = u64::from(u32::from_be_bytes([
                        payload[base],
                        payload[base + 1],
                        payload[base + 2],
                        payload[base + 3],
                    ]));
                    new_payload.extend_from_slice(&off.to_be_bytes());
                }
                *kind = *b"co64";
                *payload = new_payload;
            }
        }
    }
    Ok(())
}

fn rewrite_chunk_offsets(node: &mut Mp4Node, segments: &[MdatSegment]) -> Result<(), PostError> {
    match node {
        Mp4Node::Container { children, .. } => {
            for c in children {
                rewrite_chunk_offsets(c, segments)?;
            }
        }
        Mp4Node::Leaf { kind, payload } => {
            if kind == b"stco" {
                if payload.len() < 8 {
                    return Err(PostError::InvalidContainer("truncated 'stco' box".into()));
                }
                let count =
                    u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                if payload.len() < 8 + count * 4 {
                    return Err(PostError::InvalidContainer("corrupt 'stco' length".into()));
                }
                for i in 0..count {
                    let base = 8 + i * 4;
                    let old_off = u64::from(u32::from_be_bytes([
                        payload[base],
                        payload[base + 1],
                        payload[base + 2],
                        payload[base + 3],
                    ]));
                    let mapped = map_mdat_offset(old_off, segments)?;
                    let mapped32 = u32::try_from(mapped).map_err(|_| {
                        PostError::InvalidContainer("mapped chunk offset overflows stco".into())
                    })?;
                    payload[base..base + 4].copy_from_slice(&mapped32.to_be_bytes());
                }
            } else if kind == b"co64" {
                if payload.len() < 8 {
                    return Err(PostError::InvalidContainer("truncated 'co64' box".into()));
                }
                let count =
                    u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                if payload.len() < 8 + count * 8 {
                    return Err(PostError::InvalidContainer("corrupt 'co64' length".into()));
                }
                for i in 0..count {
                    let base = 8 + i * 8;
                    let old_off = u64::from_be_bytes([
                        payload[base],
                        payload[base + 1],
                        payload[base + 2],
                        payload[base + 3],
                        payload[base + 4],
                        payload[base + 5],
                        payload[base + 6],
                        payload[base + 7],
                    ]);
                    let mapped = map_mdat_offset(old_off, segments)?;
                    payload[base..base + 8].copy_from_slice(&mapped.to_be_bytes());
                }
            }
        }
    }
    Ok(())
}

fn map_mdat_offset(old_off: u64, segments: &[MdatSegment]) -> Result<u64, PostError> {
    for seg in segments {
        let seg_end = seg.src_payload_offset.saturating_add(seg.len);
        if old_off >= seg.src_payload_offset && old_off < seg_end {
            return Ok(seg.out_payload_offset + (old_off - seg.src_payload_offset));
        }
    }
    Err(PostError::InvalidContainer(format!(
        "chunk offset {old_off} does not point inside any 'mdat' box"
    )))
}

fn default_ftyp_node() -> Mp4Node {
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(b"isom");
    payload.extend_from_slice(&512_u32.to_be_bytes());
    payload.extend_from_slice(b"isom");
    payload.extend_from_slice(b"iso2");
    payload.extend_from_slice(b"mp41");
    Mp4Node::Leaf {
        kind: *b"ftyp",
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_box(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(payload);
        out
    }

    fn make_synthetic_mp4(handler: [u8; 4], sample_bytes: &[u8], duration: u32) -> Vec<u8> {
        let ftyp = make_box(*b"ftyp", b"isom\x00\x00\x02\x00isommp41");

        let mut mvhd_payload = vec![0_u8; 96];
        mvhd_payload[12..16].copy_from_slice(&1000_u32.to_be_bytes()); // timescale
        mvhd_payload[16..20].copy_from_slice(&duration.to_be_bytes());
        mvhd_payload[92..96].copy_from_slice(&2_u32.to_be_bytes());
        let mvhd = make_box(*b"mvhd", &mvhd_payload);

        let mut tkhd_payload = vec![0_u8; 80];
        tkhd_payload[12..16].copy_from_slice(&1_u32.to_be_bytes()); // track_id = 1
        let tkhd = make_box(*b"tkhd", &tkhd_payload);

        let mut hdlr_payload = vec![0_u8; 24];
        hdlr_payload[8..12].copy_from_slice(&handler);
        let hdlr = make_box(*b"hdlr", &hdlr_payload);

        // Build moov first with placeholder stco offset=0, then compute exact mdat offset
        let make_moov_with_offset = |chunk_off: u32| -> Vec<u8> {
            let mut stco_payload = Vec::new();
            stco_payload.extend_from_slice(&0_u32.to_be_bytes()); // version/flags
            stco_payload.extend_from_slice(&1_u32.to_be_bytes()); // count=1
            stco_payload.extend_from_slice(&chunk_off.to_be_bytes());
            let stco = make_box(*b"stco", &stco_payload);
            let stbl = make_box(*b"stbl", &stco);
            let minf = make_box(*b"minf", &stbl);
            let mut mdia_bytes = hdlr.clone();
            mdia_bytes.extend_from_slice(&minf);
            let mdia = make_box(*b"mdia", &mdia_bytes);
            let mut trak_bytes = tkhd.clone();
            trak_bytes.extend_from_slice(&mdia);
            let trak = make_box(*b"trak", &trak_bytes);
            let mut moov_bytes = mvhd.clone();
            moov_bytes.extend_from_slice(&trak);
            make_box(*b"moov", &moov_bytes)
        };

        let mdat = make_box(*b"mdat", sample_bytes);
        let mdat_payload_offset = (ftyp.len() + 8) as u32;
        let moov = make_moov_with_offset(mdat_payload_offset);

        let mut file = Vec::new();
        file.extend_from_slice(&ftyp);
        file.extend_from_slice(&mdat);
        file.extend_from_slice(&moov);
        file
    }

    #[test]
    fn muxes_video_and_audio_mp4_with_exact_stco_byte_offsets() {
        let dir = TempDir::new().unwrap();
        let v_path = dir.path().join("v.mp4");
        let a_path = dir.path().join("a.m4a");
        let out_path = dir.path().join("out.mp4");

        let v_payload = b"VIDEO_FRAME_PAYLOAD_001";
        let a_payload = b"AUDIO_FRAME_PAYLOAD_002";

        std::fs::write(&v_path, make_synthetic_mp4(*b"vide", v_payload, 3000)).unwrap();
        std::fs::write(&a_path, make_synthetic_mp4(*b"soun", a_payload, 4500)).unwrap();

        mux_mp4_tracks(&v_path, &a_path, &out_path).unwrap();

        let mut out_file = BufReader::new(File::open(&out_path).unwrap());
        let out_len = out_file.seek(SeekFrom::End(0)).unwrap();
        let boxes = scan_top_level_boxes(&mut out_file, out_len).unwrap();
        assert_eq!(&boxes[0].kind, b"ftyp");
        assert_eq!(&boxes[1].kind, b"moov");
        assert_eq!(&boxes[2].kind, b"mdat");

        let moov_bytes = read_box_payload(&mut out_file, &boxes[1]).unwrap();
        let moov = parse_container_tree(*b"moov", &moov_bytes).unwrap();
        let Mp4Node::Container { children, .. } = &moov else {
            panic!("expected moov container");
        };
        assert_eq!(children.len(), 3); // mvhd + video trak + audio trak

        // Verify mvhd duration is max(3000, 4500) = 4500 and next_track_id = 3
        let Mp4Node::Leaf {
            payload: mvhd_p, ..
        } = &children[0]
        else {
            panic!("expected mvhd");
        };
        assert_eq!(
            u32::from_be_bytes([mvhd_p[16], mvhd_p[17], mvhd_p[18], mvhd_p[19]]),
            4500
        );
        assert_eq!(
            u32::from_be_bytes([mvhd_p[92], mvhd_p[93], mvhd_p[94], mvhd_p[95]]),
            3
        );

        // Verify both stco offsets point to exact video/audio bytes in output mdat
        let read_stco_off = |trak: &Mp4Node| -> u32 {
            let mdia = find_child_node(trak, *b"mdia").unwrap();
            let minf = find_child_node(mdia, *b"minf").unwrap();
            let stbl = find_child_node(minf, *b"stbl").unwrap();
            let Mp4Node::Leaf { payload, .. } = find_child_node(stbl, *b"stco").unwrap() else {
                panic!("expected stco");
            };
            u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]])
        };

        let v_off = u64::from(read_stco_off(&children[1]));
        let a_off = u64::from(read_stco_off(&children[2]));

        let mut got_v = vec![0_u8; v_payload.len()];
        out_file.seek(SeekFrom::Start(v_off)).unwrap();
        out_file.read_exact(&mut got_v).unwrap();
        assert_eq!(&got_v, v_payload);

        let mut got_a = vec![0_u8; a_payload.len()];
        out_file.seek(SeekFrom::Start(a_off)).unwrap();
        out_file.read_exact(&mut got_a).unwrap();
        assert_eq!(&got_a, a_payload);
    }

    #[test]
    fn rejects_fragmented_mp4_cleanly() {
        let dir = TempDir::new().unwrap();
        let v_path = dir.path().join("frag.mp4");
        let a_path = dir.path().join("a.m4a");
        let out_path = dir.path().join("out.mp4");

        let mut frag = make_synthetic_mp4(*b"vide", b"abc", 1000);
        frag.extend_from_slice(&make_box(*b"moof", b"\x00\x00\x00\x00"));
        std::fs::write(&v_path, frag).unwrap();
        std::fs::write(&a_path, make_synthetic_mp4(*b"soun", b"def", 1000)).unwrap();

        let err = mux_mp4_tracks(&v_path, &a_path, &out_path).unwrap_err();
        assert!(matches!(err, PostError::UnsupportedNativeMux(_)));
    }
}
