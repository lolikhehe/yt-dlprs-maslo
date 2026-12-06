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

struct PosReader<R> {
    inner: R,
    pos: u64,
}

impl<R: Read + Seek> PosReader<R> {
    fn new(inner: R) -> Self {
        Self { inner, pos: 0 }
    }

    #[inline]
    fn seek_to(&mut self, target: u64) -> std::io::Result<()> {
        if self.pos != target {
            self.inner.seek(SeekFrom::Start(target))?;
            self.pos = target;
        }
        Ok(())
    }
}

impl<R: Read> Read for PosReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

fn container_encoded_len(children: &[&Mp4Node]) -> u64 {
    let payload_len: u64 = children.iter().map(|c| c.encoded_len()).sum();
    let total = 8_u64.saturating_add(payload_len);
    if total > u64::from(u32::MAX) {
        16_u64.saturating_add(payload_len)
    } else {
        total
    }
}

/// Losslessly mux a video-only MP4 and an audio-only MP4/M4A into a single MP4 file
/// in pure Rust.
///
/// Supports both classic ISO-BMFF (2-pass `stco`/`co64` + `tkhd`/`mvhd` fast-start muxing)
/// and fragmented ISO-BMFF (`mvex`/`moof`/`mdat` timestamp-interleaved muxing).
/// Mixed classic + fragmented inputs return `PostError::UnsupportedNativeMux`.
pub fn mux_mp4_tracks(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<(), PostError> {
    let v_raw = File::open(video_path)?;
    let a_raw = File::open(audio_path)?;
    let v_len = v_raw.metadata()?.len();
    let a_len = a_raw.metadata()?.len();

    let mut v_file = PosReader::new(BufReader::with_capacity(1024 * 1024, v_raw));
    let mut a_file = PosReader::new(BufReader::with_capacity(1024 * 1024, a_raw));

    let v_boxes = scan_top_level_boxes(&mut v_file, v_len)?;
    let a_boxes = scan_top_level_boxes(&mut a_file, a_len)?;

    let v_moov_hdr = find_box(&v_boxes, *b"moov")
        .ok_or_else(|| PostError::InvalidContainer("video MP4 missing 'moov' box".into()))?;
    let a_moov_hdr = find_box(&a_boxes, *b"moov")
        .ok_or_else(|| PostError::InvalidContainer("audio MP4 missing 'moov' box".into()))?;

    let v_moov = {
        let v_moov_bytes = read_box_payload(&mut v_file, v_moov_hdr)?;
        parse_container_tree(*b"moov", &v_moov_bytes)?
    };
    let a_moov = {
        let a_moov_bytes = read_box_payload(&mut a_file, a_moov_hdr)?;
        parse_container_tree(*b"moov", &a_moov_bytes)?
    };

    let v_is_frag = v_boxes.iter().any(|b| &b.kind == b"moof") || has_child_box(&v_moov, *b"mvex");
    let a_is_frag = a_boxes.iter().any(|b| &b.kind == b"moof") || has_child_box(&a_moov, *b"mvex");

    if v_is_frag != a_is_frag {
        return Err(PostError::UnsupportedNativeMux(
            "mixed classic and fragmented MP4 inputs require ffmpeg fallback".into(),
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

    if v_is_frag {
        return mux_fragmented_mp4(
            &mut v_file,
            &mut a_file,
            &v_boxes,
            &a_boxes,
            &v_moov,
            &a_moov,
            &ftyp_node,
            mvhd_node,
            video_trak,
            audio_trak,
            output_path,
        );
    }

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
    let tentative_moov_len = container_encoded_len(&[&mvhd_node, &video_trak, &audio_trak]);
    let est_total_bytes = ftyp_node
        .encoded_len()
        .saturating_add(tentative_moov_len)
        .saturating_add(mdat_header_len)
        .saturating_add(total_mdat_payload);

    if est_total_bytes > u64::from(u32::MAX) {
        upgrade_stco_to_co64(&mut video_trak)?;
        upgrade_stco_to_co64(&mut audio_trak)?;
    }

    // Recompute exact `moov` size now that chunk table widths (stco vs co64) are locked
    let ftyp_len = ftyp_node.encoded_len();
    let moov_len = container_encoded_len(&[&mvhd_node, &video_trak, &audio_trak]);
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
    let mut out = BufWriter::with_capacity(1024 * 1024, File::create(output_path)?);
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

struct FragRef<'a> {
    is_video: bool,
    decode_time_sec: f64,
    order: usize,
    moof_hdr: &'a BoxHeader,
    mdat_hdr: &'a BoxHeader,
}

#[allow(clippy::too_many_arguments)]
fn mux_fragmented_mp4(
    v_file: &mut PosReader<BufReader<File>>,
    a_file: &mut PosReader<BufReader<File>>,
    v_boxes: &[BoxHeader],
    a_boxes: &[BoxHeader],
    v_moov: &Mp4Node,
    a_moov: &Mp4Node,
    ftyp_node: &Mp4Node,
    mvhd_node: Mp4Node,
    video_trak: Mp4Node,
    audio_trak: Mp4Node,
    output_path: &Path,
) -> Result<(), PostError> {
    let v_timescale = read_mdhd_timescale(&video_trak).unwrap_or(1000).max(1);
    let a_timescale = read_mdhd_timescale(&audio_trak).unwrap_or(48_000).max(1);

    let v_trex = build_trex_node(v_moov, 1);
    let a_trex = build_trex_node(a_moov, 2);
    let mvex_node = Mp4Node::Container {
        kind: *b"mvex",
        children: vec![v_trex, a_trex],
    };

    let init_box = Mp4Node::Container {
        kind: *b"moov",
        children: vec![mvhd_node, video_trak, audio_trak, mvex_node],
    };

    let v_pairs = collect_moof_mdat_pairs(v_boxes)?;
    let a_pairs = collect_moof_mdat_pairs(a_boxes)?;
    if v_pairs.is_empty() || a_pairs.is_empty() {
        return Err(PostError::InvalidContainer(
            "fragmented MP4 missing moof/mdat fragment pairs".into(),
        ));
    }

    let mut scratch = Vec::<u8>::with_capacity(16 * 1024);
    let mut frags: Vec<FragRef<'_>> = Vec::with_capacity(v_pairs.len() + a_pairs.len());
    for (idx, (moof_hdr, mdat_hdr)) in v_pairs.into_iter().enumerate() {
        read_box_payload_into(v_file, moof_hdr, &mut scratch)?;
        let dts = scan_moof_tfdt(&scratch).unwrap_or(idx as u64) as f64 / f64::from(v_timescale);
        frags.push(FragRef {
            is_video: true,
            decode_time_sec: dts,
            order: idx,
            moof_hdr,
            mdat_hdr,
        });
    }
    for (idx, (moof_hdr, mdat_hdr)) in a_pairs.into_iter().enumerate() {
        read_box_payload_into(a_file, moof_hdr, &mut scratch)?;
        let dts = scan_moof_tfdt(&scratch).unwrap_or(idx as u64) as f64 / f64::from(a_timescale);
        frags.push(FragRef {
            is_video: false,
            decode_time_sec: dts,
            order: idx,
            moof_hdr,
            mdat_hdr,
        });
    }

    frags.sort_by(|lhs, rhs| {
        lhs.decode_time_sec
            .total_cmp(&rhs.decode_time_sec)
            .then_with(|| rhs.is_video.cmp(&lhs.is_video))
            .then_with(|| lhs.order.cmp(&rhs.order))
    });

    let mut out = BufWriter::with_capacity(1024 * 1024, File::create(output_path)?);
    ftyp_node.write_to(&mut out)?;
    init_box.write_to(&mut out)?;

    for (seq_idx, frag) in frags.iter().enumerate() {
        let seq_num = u32::try_from(seq_idx + 1).unwrap_or(u32::MAX);
        let track_id = if frag.is_video { 1 } else { 2 };
        let src_file = if frag.is_video {
            &mut *v_file
        } else {
            &mut *a_file
        };

        read_box_payload_into(src_file, frag.moof_hdr, &mut scratch)?;
        let mut frag_tree = parse_container_tree(*b"moof", &scratch)?;
        let mdat_payload_len = frag.mdat_hdr.payload_len();
        let mdat_hdr_len: u64 = if mdat_payload_len.saturating_add(8) > u64::from(u32::MAX) {
            16
        } else {
            8
        };
        rewrite_moof_fragment(&mut frag_tree, seq_num, track_id, mdat_hdr_len)?;

        frag_tree.write_to(&mut out)?;
        if mdat_hdr_len == 8 {
            let mdat_total = 8_u64.saturating_add(mdat_payload_len) as u32;
            out.write_all(&mdat_total.to_be_bytes())?;
            out.write_all(b"mdat")?;
        } else {
            let mdat_total = 16_u64.saturating_add(mdat_payload_len);
            out.write_all(&1_u32.to_be_bytes())?;
            out.write_all(b"mdat")?;
            out.write_all(&mdat_total.to_be_bytes())?;
        }
        copy_file_slice(
            src_file,
            frag.mdat_hdr.payload_offset(),
            mdat_payload_len,
            &mut out,
        )?;
    }

    out.flush()?;
    Ok(())
}

fn collect_moof_mdat_pairs(
    boxes: &[BoxHeader],
) -> Result<Vec<(&BoxHeader, &BoxHeader)>, PostError> {
    let mut pairs = Vec::new();
    let mut i = 0;
    while i < boxes.len() {
        if &boxes[i].kind == b"moof" {
            let mut mdat_found = None;
            let mut j = i + 1;
            while j < boxes.len() {
                if &boxes[j].kind == b"mdat" {
                    mdat_found = Some(&boxes[j]);
                    break;
                }
                if &boxes[j].kind == b"moof" {
                    break;
                }
                j += 1;
            }
            let mdat_hdr = mdat_found.ok_or_else(|| {
                PostError::InvalidContainer("'moof' fragment without matching 'mdat'".into())
            })?;
            pairs.push((&boxes[i], mdat_hdr));
            i = j + 1;
        } else {
            i += 1;
        }
    }
    Ok(pairs)
}

fn read_mdhd_timescale(trak: &Mp4Node) -> Option<u32> {
    let mdia = find_child_node(trak, *b"mdia")?;
    let Mp4Node::Leaf { payload, .. } = find_child_node(mdia, *b"mdhd")? else {
        return None;
    };
    let version = *payload.first()?;
    if version == 0 && payload.len() >= 16 {
        Some(u32::from_be_bytes([
            payload[12],
            payload[13],
            payload[14],
            payload[15],
        ]))
    } else if version == 1 && payload.len() >= 24 {
        Some(u32::from_be_bytes([
            payload[20],
            payload[21],
            payload[22],
            payload[23],
        ]))
    } else {
        None
    }
}

fn build_trex_node(moov: &Mp4Node, target_track_id: u32) -> Mp4Node {
    if let Some(Mp4Node::Container { children, .. }) = find_child_node(moov, *b"mvex")
        && let Some(Mp4Node::Leaf { payload, .. }) = children.iter().find(|c| c.kind() == *b"trex")
        && payload.len() >= 24
    {
        let mut p = payload.clone();
        p[4..8].copy_from_slice(&target_track_id.to_be_bytes());
        return Mp4Node::Leaf {
            kind: *b"trex",
            payload: p,
        };
    }

    let mut payload = vec![0_u8; 24];
    payload[4..8].copy_from_slice(&target_track_id.to_be_bytes());
    payload[8..12].copy_from_slice(&1_u32.to_be_bytes());
    Mp4Node::Leaf {
        kind: *b"trex",
        payload,
    }
}

fn scan_moof_tfdt(moof_payload: &[u8]) -> Option<u64> {
    let mut pos = 0_usize;
    while pos + 8 <= moof_payload.len() {
        let (size, hdr_len, kind) = read_child_box_hdr(moof_payload, pos)?;
        let end = pos.checked_add(size)?;
        if end > moof_payload.len() {
            return None;
        }
        if &kind == b"traf" {
            let traf = &moof_payload[pos + hdr_len..end];
            let mut tpos = 0_usize;
            while tpos + 8 <= traf.len() {
                let (tsize, thdr_len, tkind) = read_child_box_hdr(traf, tpos)?;
                let tend = tpos.checked_add(tsize)?;
                if tend > traf.len() {
                    return None;
                }
                if &tkind == b"tfdt" {
                    let payload = &traf[tpos + thdr_len..tend];
                    let version = *payload.first()?;
                    return if version == 0 && payload.len() >= 8 {
                        Some(u64::from(u32::from_be_bytes([
                            payload[4], payload[5], payload[6], payload[7],
                        ])))
                    } else if version == 1 && payload.len() >= 12 {
                        Some(u64::from_be_bytes([
                            payload[4],
                            payload[5],
                            payload[6],
                            payload[7],
                            payload[8],
                            payload[9],
                            payload[10],
                            payload[11],
                        ]))
                    } else {
                        None
                    };
                }
                tpos = tend;
            }
        }
        pos = end;
    }
    None
}

fn read_child_box_hdr(buf: &[u8], pos: usize) -> Option<(usize, usize, [u8; 4])> {
    if buf.len().saturating_sub(pos) < 8 {
        return None;
    }
    let size32 = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
    let kind = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
    let (size, hdr_len) = if size32 == 1 {
        if buf.len().saturating_sub(pos) < 16 {
            return None;
        }
        let s64 = u64::from_be_bytes([
            buf[pos + 8],
            buf[pos + 9],
            buf[pos + 10],
            buf[pos + 11],
            buf[pos + 12],
            buf[pos + 13],
            buf[pos + 14],
            buf[pos + 15],
        ]);
        (usize::try_from(s64).ok()?, 16_usize)
    } else if size32 == 0 {
        (buf.len() - pos, 8_usize)
    } else {
        (size32 as usize, 8_usize)
    };
    if size < hdr_len {
        return None;
    }
    Some((size, hdr_len, kind))
}

fn rewrite_moof_fragment(
    moof: &mut Mp4Node,
    seq_num: u32,
    track_id: u32,
    mdat_hdr_len: u64,
) -> Result<(), PostError> {
    let Mp4Node::Container { children, .. } = moof else {
        return Err(PostError::InvalidContainer(
            "expected 'moof' container".into(),
        ));
    };

    for child in children.iter_mut() {
        if child.kind() == *b"mfhd"
            && let Mp4Node::Leaf { payload, .. } = child
        {
            if payload.len() < 8 {
                return Err(PostError::InvalidContainer("truncated 'mfhd' box".into()));
            }
            payload[4..8].copy_from_slice(&seq_num.to_be_bytes());
        } else if child.kind() == *b"traf" {
            let mut default_sample_size = 0_u32;
            if let Mp4Node::Container {
                children: traf_children,
                ..
            } = child
            {
                for tc in traf_children.iter_mut() {
                    if tc.kind() == *b"tfhd"
                        && let Mp4Node::Leaf { payload, .. } = tc
                    {
                        default_sample_size = rewrite_tfhd(payload, track_id)?;
                    }
                }
                for tc in traf_children.iter_mut() {
                    if tc.kind() == *b"trun"
                        && let Mp4Node::Leaf { payload, .. } = tc
                    {
                        ensure_trun_data_offset_field(payload)?;
                    }
                }
            }
            let _ = default_sample_size;
        }
    }

    // `moof` size is now finalized; compute exact `trun.data_offset` relative to `moof` start
    let moof_len = moof.encoded_len();
    let mut cur_data_offset =
        i32::try_from(moof_len.saturating_add(mdat_hdr_len)).map_err(|_| {
            PostError::InvalidContainer("fragment moof+mdat offset overflows i32".into())
        })?;

    let Mp4Node::Container { children, .. } = moof else {
        return Ok(());
    };
    for child in children.iter_mut() {
        if child.kind() == *b"traf"
            && let Mp4Node::Container {
                children: traf_children,
                ..
            } = child
        {
            let mut default_sample_size = 0_u32;
            for tc in traf_children.iter() {
                if tc.kind() == *b"tfhd"
                    && let Mp4Node::Leaf { payload, .. } = tc
                {
                    default_sample_size = read_tfhd_default_sample_size(payload);
                }
            }
            for tc in traf_children.iter_mut() {
                if tc.kind() == *b"trun"
                    && let Mp4Node::Leaf { payload, .. } = tc
                {
                    payload[8..12].copy_from_slice(&cur_data_offset.to_be_bytes());
                    let trun_data_bytes = compute_trun_data_bytes(payload, default_sample_size)?;
                    cur_data_offset = cur_data_offset
                        .saturating_add(i32::try_from(trun_data_bytes).unwrap_or(i32::MAX));
                }
            }
        }
    }

    Ok(())
}

fn rewrite_tfhd(payload: &mut Vec<u8>, track_id: u32) -> Result<u32, PostError> {
    if payload.len() < 8 {
        return Err(PostError::InvalidContainer("truncated 'tfhd' box".into()));
    }
    let version = payload[0];
    let old_flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let mut pos = 8_usize;

    if (old_flags & 0x0000_0001) != 0 {
        if payload.len() < pos + 8 {
            return Err(PostError::InvalidContainer(
                "truncated 'tfhd' base_data_offset".into(),
            ));
        }
        // Strip base_data_offset so default-base-is-moof applies cleanly
        payload.drain(pos..pos + 8);
    }

    let new_flags = (old_flags & !0x0000_0001) | 0x0002_0000;
    let flag_bytes = new_flags.to_be_bytes();
    payload[0] = version;
    payload[1] = flag_bytes[1];
    payload[2] = flag_bytes[2];
    payload[3] = flag_bytes[3];
    payload[4..8].copy_from_slice(&track_id.to_be_bytes());

    if (new_flags & 0x0000_0002) != 0 {
        pos += 4; // sample_description_index
    }
    if (new_flags & 0x0000_0008) != 0 {
        pos += 4; // default_sample_duration
    }
    let default_size = if (new_flags & 0x0000_0010) != 0 && payload.len() >= pos + 4 {
        u32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ])
    } else {
        0
    };
    Ok(default_size)
}

fn read_tfhd_default_sample_size(payload: &[u8]) -> u32 {
    if payload.len() < 8 {
        return 0;
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let mut pos = 8_usize;
    if (flags & 0x0000_0001) != 0 {
        pos += 8;
    }
    if (flags & 0x0000_0002) != 0 {
        pos += 4;
    }
    if (flags & 0x0000_0008) != 0 {
        pos += 4;
    }
    if (flags & 0x0000_0010) != 0 && payload.len() >= pos + 4 {
        u32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ])
    } else {
        0
    }
}

fn ensure_trun_data_offset_field(payload: &mut Vec<u8>) -> Result<(), PostError> {
    if payload.len() < 8 {
        return Err(PostError::InvalidContainer("truncated 'trun' box".into()));
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    if (flags & 0x0000_0001) == 0 {
        let new_flags = flags | 0x0000_0001;
        let fb = new_flags.to_be_bytes();
        payload[1] = fb[1];
        payload[2] = fb[2];
        payload[3] = fb[3];
        payload.splice(8..8, [0, 0, 0, 0]);
    }
    if payload.len() < 12 {
        return Err(PostError::InvalidContainer(
            "truncated 'trun' data_offset".into(),
        ));
    }
    Ok(())
}

fn compute_trun_data_bytes(payload: &[u8], default_sample_size: u32) -> Result<u64, PostError> {
    if payload.len() < 8 {
        return Err(PostError::InvalidContainer("truncated 'trun' box".into()));
    }
    let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
    let sample_count =
        u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
    let mut pos = 8_usize;
    if (flags & 0x0000_0001) != 0 {
        pos += 4; // data_offset
    }
    if (flags & 0x0000_0004) != 0 {
        pos += 4; // first_sample_flags
    }

    let has_dur = (flags & 0x0000_0100) != 0;
    let has_size = (flags & 0x0000_0200) != 0;
    let has_flags = (flags & 0x0000_0400) != 0;
    let has_cto = (flags & 0x0000_0800) != 0;

    if !has_size {
        return Ok(u64::from(default_sample_size) * (sample_count as u64));
    }

    let mut total = 0_u64;
    for _ in 0..sample_count {
        if has_dur {
            pos += 4;
        }
        if payload.len() < pos + 4 {
            return Err(PostError::InvalidContainer(
                "truncated 'trun' sample table".into(),
            ));
        }
        let sz = u32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]);
        total = total.saturating_add(u64::from(sz));
        pos += 4;
        if has_flags {
            pos += 4;
        }
        if has_cto {
            pos += 4;
        }
    }
    Ok(total)
}

fn copy_file_slice<R: Read + Seek, W: Write>(
    src: &mut PosReader<R>,
    offset: u64,
    len: u64,
    dst: &mut W,
) -> Result<(), PostError> {
    src.seek_to(offset)?;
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
    reader: &mut PosReader<R>,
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
        reader.seek_to(offset)?;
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

fn find_box(boxes: &[BoxHeader], kind: [u8; 4]) -> Option<&BoxHeader> {
    boxes.iter().find(|b| b.kind == kind)
}

fn read_box_payload<R: Read + Seek>(
    reader: &mut PosReader<R>,
    hdr: &BoxHeader,
) -> Result<Vec<u8>, PostError> {
    let mut buf = Vec::new();
    read_box_payload_into(reader, hdr, &mut buf)?;
    Ok(buf)
}

fn read_box_payload_into<R: Read + Seek>(
    reader: &mut PosReader<R>,
    hdr: &BoxHeader,
    buf: &mut Vec<u8>,
) -> Result<(), PostError> {
    let len = usize::try_from(hdr.payload_len()).map_err(|_| {
        PostError::InvalidContainer("MP4 metadata box exceeds addressable size".into())
    })?;
    if len > 128 * 1024 * 1024 {
        return Err(PostError::InvalidContainer(
            "MP4 metadata box exceeds 128 MiB safety limit".into(),
        ));
    }
    reader.seek_to(hdr.payload_offset())?;
    buf.resize(len, 0);
    reader.read_exact(buf)?;
    Ok(())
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
        b"moov"
            | b"trak"
            | b"mdia"
            | b"minf"
            | b"stbl"
            | b"edts"
            | b"mvex"
            | b"udta"
            | b"moof"
            | b"traf"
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

        let raw_out = File::open(&out_path).unwrap();
        let out_len = raw_out.metadata().unwrap().len();
        let mut out_file = PosReader::new(BufReader::new(raw_out));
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
        out_file.seek_to(v_off).unwrap();
        out_file.read_exact(&mut got_v).unwrap();
        assert_eq!(&got_v, v_payload);

        let mut got_a = vec![0_u8; a_payload.len()];
        out_file.seek_to(a_off).unwrap();
        out_file.read_exact(&mut got_a).unwrap();
        assert_eq!(&got_a, a_payload);
    }

    fn make_synthetic_frag_mp4(
        handler: [u8; 4],
        timescale: u32,
        fragments: &[(u64, &[u8])],
    ) -> Vec<u8> {
        let ftyp = make_box(*b"ftyp", b"iso5\x00\x00\x02\x00iso5iso6mp41");

        let mut mvhd_payload = vec![0_u8; 96];
        mvhd_payload[12..16].copy_from_slice(&1000_u32.to_be_bytes());
        mvhd_payload[16..20].copy_from_slice(&2000_u32.to_be_bytes());
        mvhd_payload[92..96].copy_from_slice(&2_u32.to_be_bytes());
        let mvhd = make_box(*b"mvhd", &mvhd_payload);

        let mut tkhd_payload = vec![0_u8; 80];
        tkhd_payload[12..16].copy_from_slice(&1_u32.to_be_bytes());
        let tkhd = make_box(*b"tkhd", &tkhd_payload);

        let mut media_hdr_p = vec![0_u8; 24];
        media_hdr_p[12..16].copy_from_slice(&timescale.to_be_bytes());
        let media_hdr = make_box(*b"mdhd", &media_hdr_p);

        let mut hdlr_payload = vec![0_u8; 24];
        hdlr_payload[8..12].copy_from_slice(&handler);
        let hdlr = make_box(*b"hdlr", &hdlr_payload);

        let stbl = make_box(*b"stbl", &[]);
        let minf = make_box(*b"minf", &stbl);
        let mut mdia_bytes = media_hdr;
        mdia_bytes.extend_from_slice(&hdlr);
        mdia_bytes.extend_from_slice(&minf);
        let mdia = make_box(*b"mdia", &mdia_bytes);
        let mut trak_bytes = tkhd;
        trak_bytes.extend_from_slice(&mdia);
        let trak = make_box(*b"trak", &trak_bytes);

        let mut trex_payload = vec![0_u8; 24];
        trex_payload[4..8].copy_from_slice(&1_u32.to_be_bytes());
        trex_payload[8..12].copy_from_slice(&1_u32.to_be_bytes());
        let mvex = make_box(*b"mvex", &make_box(*b"trex", &trex_payload));

        let mut moov_bytes = mvhd;
        moov_bytes.extend_from_slice(&trak);
        moov_bytes.extend_from_slice(&mvex);
        let moov = make_box(*b"moov", &moov_bytes);

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov);

        for (idx, &(dts, payload)) in fragments.iter().enumerate() {
            let mut mfhd_p = vec![0_u8; 8];
            mfhd_p[4..8].copy_from_slice(&((idx + 1) as u32).to_be_bytes());
            let frag_hdr = make_box(*b"mfhd", &mfhd_p);

            // tfhd with base_data_offset (0x01) + default_sample_size (0x10)
            let mut tfhd_p = vec![0_u8; 20];
            tfhd_p[3] = 0x11;
            tfhd_p[4..8].copy_from_slice(&1_u32.to_be_bytes());
            tfhd_p[16..20].copy_from_slice(&(payload.len() as u32).to_be_bytes());
            let track_frag_hdr = make_box(*b"tfhd", &tfhd_p);

            let mut tfdt_p = vec![0_u8; 12];
            tfdt_p[0] = 1; // version 1 (64-bit)
            tfdt_p[4..12].copy_from_slice(&dts.to_be_bytes());
            let tfdt = make_box(*b"tfdt", &tfdt_p);

            // trun with sample_count=1, no data_offset flag yet
            let mut trun_p = vec![0_u8; 8];
            trun_p[4..8].copy_from_slice(&1_u32.to_be_bytes());
            let trun = make_box(*b"trun", &trun_p);

            let mut tf_bytes = track_frag_hdr;
            tf_bytes.extend_from_slice(&tfdt);
            tf_bytes.extend_from_slice(&trun);
            let tf_box = make_box(*b"traf", &tf_bytes);

            let mut frag_bytes = frag_hdr;
            frag_bytes.extend_from_slice(&tf_box);
            let frag_box = make_box(*b"moof", &frag_bytes);
            let mdat = make_box(*b"mdat", payload);

            out.extend_from_slice(&frag_box);
            out.extend_from_slice(&mdat);
        }
        out
    }

    #[test]
    fn muxes_fragmented_video_and_audio_mp4_with_interleaved_moof_mdat() {
        let dir = TempDir::new().unwrap();
        let v_path = dir.path().join("v_frag.mp4");
        let a_path = dir.path().join("a_frag.m4a");
        let out_path = dir.path().join("out_frag.mp4");

        // Video timescale = 1000 (0.0s, 1.0s), Audio timescale = 48000 (0.5s, 1.5s)
        let v_bytes = make_synthetic_frag_mp4(*b"vide", 1000, &[(0, b"VID_0"), (1000, b"VID_1")]);
        let a_bytes =
            make_synthetic_frag_mp4(*b"soun", 48_000, &[(24_000, b"AUD_0"), (72_000, b"AUD_1")]);

        std::fs::write(&v_path, v_bytes).unwrap();
        std::fs::write(&a_path, a_bytes).unwrap();

        mux_mp4_tracks(&v_path, &a_path, &out_path).unwrap();

        let raw_out = File::open(&out_path).unwrap();
        let out_len = raw_out.metadata().unwrap().len();
        let mut out_file = PosReader::new(BufReader::new(raw_out));
        let boxes = scan_top_level_boxes(&mut out_file, out_len).unwrap();

        // ftyp, moov, plus 4 (moof, mdat) pairs = 10 top-level boxes
        assert_eq!(boxes.len(), 10);
        assert_eq!(&boxes[0].kind, b"ftyp");
        assert_eq!(&boxes[1].kind, b"moov");

        let moov_bytes = read_box_payload(&mut out_file, &boxes[1]).unwrap();
        let moov = parse_container_tree(*b"moov", &moov_bytes).unwrap();
        let mvex = find_child_node(&moov, *b"mvex").unwrap();
        let Mp4Node::Container {
            children: mvex_kids,
            ..
        } = mvex
        else {
            panic!("expected mvex");
        };
        assert_eq!(mvex_kids.len(), 2);

        // Verify interleaved fragment order (0.0s V, 0.5s A, 1.0s V, 1.5s A) + exact trun.data_offset
        let mut collected = Vec::new();
        for pair_idx in 0..4 {
            let moof_hdr = &boxes[2 + pair_idx * 2];
            let mdat_hdr = &boxes[3 + pair_idx * 2];
            assert_eq!(&moof_hdr.kind, b"moof");
            assert_eq!(&mdat_hdr.kind, b"mdat");

            let frag_bytes = read_box_payload(&mut out_file, moof_hdr).unwrap();
            let frag_tree = parse_container_tree(*b"moof", &frag_bytes).unwrap();
            let Mp4Node::Leaf {
                payload: mfhd_p, ..
            } = find_child_node(&frag_tree, *b"mfhd").unwrap()
            else {
                panic!("expected mfhd");
            };
            assert_eq!(
                u32::from_be_bytes([mfhd_p[4], mfhd_p[5], mfhd_p[6], mfhd_p[7]]),
                (pair_idx + 1) as u32
            );

            let traf = find_child_node(&frag_tree, *b"traf").unwrap();
            let Mp4Node::Leaf {
                payload: tfhd_p, ..
            } = find_child_node(traf, *b"tfhd").unwrap()
            else {
                panic!("expected tfhd");
            };
            let tid = u32::from_be_bytes([tfhd_p[4], tfhd_p[5], tfhd_p[6], tfhd_p[7]]);
            let Mp4Node::Leaf {
                payload: trun_p, ..
            } = find_child_node(traf, *b"trun").unwrap()
            else {
                panic!("expected trun");
            };
            let data_off =
                i32::from_be_bytes([trun_p[8], trun_p[9], trun_p[10], trun_p[11]]) as u64;
            assert_eq!(moof_hdr.offset + data_off, mdat_hdr.payload_offset());

            let mdat_data = read_box_payload(&mut out_file, mdat_hdr).unwrap();
            collected.push((tid, String::from_utf8_lossy(&mdat_data).into_owned()));
        }

        assert_eq!(
            collected,
            vec![
                (1, "VID_0".into()),
                (2, "AUD_0".into()),
                (1, "VID_1".into()),
                (2, "AUD_1".into()),
            ]
        );
    }

    #[test]
    fn rejects_mixed_classic_and_fragmented_mp4_cleanly() {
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
