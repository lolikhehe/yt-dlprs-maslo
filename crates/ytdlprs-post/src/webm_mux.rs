use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::PostError;

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESCALE: u32 = 0x002A_D7B1;
const ID_DURATION: u32 = 0x4489;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;

const TARGET_TIMESCALE_NS: u64 = 1_000_000;

#[derive(Debug, Clone)]
struct EbmlElement {
    id: u32,
    data_offset: u64,
    data_len: Option<u64>,
}

#[derive(Debug, Clone)]
struct ParsedWebmMeta {
    ebml_header: Vec<u8>,
    timescale_ns: u64,
    duration_ms: Option<f64>,
    track_entries: Vec<Vec<u8>>,
    cluster_offsets: Vec<u64>,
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
    fn position(&self) -> u64 {
        self.pos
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

#[derive(Debug, Clone)]
struct MuxBlock {
    abs_ts_ms: i64,
    is_block_group: bool,
    track_num: u8,
    /// Backing buffer containing the block payload at `payload_start..payload_end`
    /// (starting AFTER `[track_vint][i16 rel_ts]`).
    raw: Vec<u8>,
    payload_start: usize,
    payload_end: usize,
    /// Extra child elements inside `BlockGroup` (such as `BlockDuration` / `ReferenceBlock`)
    block_group_extras: Vec<u8>,
}

struct ClusterBlockStream {
    reader: PosReader<BufReader<File>>,
    file_len: u64,
    timescale_ns: u64,
    cluster_offsets: Vec<u64>,
    cluster_idx: usize,
    cur_cluster_end: u64,
    cur_cluster_ts_ms: i64,
    in_cluster: bool,
    target_track: u8,
    peeked: Option<MuxBlock>,
}

impl ClusterBlockStream {
    fn new(
        path: &Path,
        timescale_ns: u64,
        cluster_offsets: Vec<u64>,
        target_track: u8,
    ) -> Result<Self, PostError> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let reader = PosReader::new(BufReader::with_capacity(1024 * 1024, file));
        let mut s = Self {
            reader,
            file_len,
            timescale_ns,
            cluster_offsets,
            cluster_idx: 0,
            cur_cluster_end: 0,
            cur_cluster_ts_ms: 0,
            in_cluster: false,
            target_track,
            peeked: None,
        };
        s.advance()?;
        Ok(s)
    }

    fn peek(&self) -> Option<&MuxBlock> {
        self.peeked.as_ref()
    }

    fn take_and_advance(&mut self) -> Result<Option<MuxBlock>, PostError> {
        let item = self.peeked.take();
        if item.is_some() {
            self.advance()?;
        }
        Ok(item)
    }

    fn advance(&mut self) -> Result<(), PostError> {
        loop {
            if !self.in_cluster {
                if self.cluster_idx >= self.cluster_offsets.len() {
                    self.peeked = None;
                    return Ok(());
                }
                let off = self.cluster_offsets[self.cluster_idx];
                self.cluster_idx += 1;
                self.reader.seek_to(off)?;
                let elem = read_ebml_header(&mut self.reader, None)?;
                if elem.id != ID_CLUSTER {
                    continue;
                }
                self.cur_cluster_end = elem
                    .data_len
                    .map_or(self.file_len, |l| elem.data_offset.saturating_add(l))
                    .min(self.file_len);
                self.cur_cluster_ts_ms = 0;
                self.reader.seek_to(elem.data_offset)?;
                self.in_cluster = true;
            }

            if self.reader.position() >= self.cur_cluster_end {
                self.in_cluster = false;
                continue;
            }

            let elem = read_ebml_header(&mut self.reader, Some(self.cur_cluster_end))?;
            let Some(data_len) = elem.data_len else {
                self.in_cluster = false;
                continue;
            };
            let next_pos = elem.data_offset.saturating_add(data_len);
            if next_pos > self.cur_cluster_end {
                return Err(PostError::InvalidContainer(
                    "WebM cluster child exceeds cluster bounds".into(),
                ));
            }

            match elem.id {
                ID_TIMESTAMP => {
                    let raw = read_uint_be(&mut self.reader, data_len as usize)?;
                    let ms = (u128::from(raw) * u128::from(self.timescale_ns))
                        / u128::from(TARGET_TIMESCALE_NS);
                    self.cur_cluster_ts_ms = i64::try_from(ms).unwrap_or(i64::MAX);
                }
                ID_SIMPLE_BLOCK => {
                    let buf = read_exact_vec(&mut self.reader, data_len as usize)?;
                    if let Some((rel_ts, rest_offset)) = parse_block_prefix(&buf) {
                        let rel_ms = scale_rel_ts(rel_ts, self.timescale_ns);
                        let payload_end = buf.len();
                        self.peeked = Some(MuxBlock {
                            abs_ts_ms: self.cur_cluster_ts_ms.saturating_add(rel_ms),
                            is_block_group: false,
                            track_num: self.target_track,
                            raw: buf,
                            payload_start: rest_offset,
                            payload_end,
                            block_group_extras: Vec::new(),
                        });
                        return Ok(());
                    }
                }
                ID_BLOCK_GROUP => {
                    let buf = read_exact_vec(&mut self.reader, data_len as usize)?;
                    if let Some(blk) = parse_block_group(
                        buf,
                        self.cur_cluster_ts_ms,
                        self.timescale_ns,
                        self.target_track,
                    )? {
                        self.peeked = Some(blk);
                        return Ok(());
                    }
                }
                _ => {
                    self.reader.seek_to(next_pos)?;
                }
            }
        }
    }
}

/// Losslessly mux a video-only `WebM` and an audio-only `WebM`/Opus-in-`WebM` into a single `WebM` file
/// in pure Rust (EBML VINT rewrite + two-way timestamp-sorted `Cluster` interleave).
pub fn mux_webm_tracks(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<(), PostError> {
    let v_meta = parse_webm_meta(video_path)?;
    let a_meta = parse_webm_meta(audio_path)?;

    let v_track = select_track_entry(&v_meta.track_entries, 1)
        .or_else(|| v_meta.track_entries.first())
        .ok_or_else(|| PostError::InvalidContainer("video WebM missing video TrackEntry".into()))?;
    let a_track = select_track_entry(&a_meta.track_entries, 2)
        .or_else(|| a_meta.track_entries.first())
        .ok_or_else(|| PostError::InvalidContainer("audio WebM missing audio TrackEntry".into()))?;

    let v_track_rewritten = rewrite_track_entry_number(v_track, 1)?;
    let a_track_rewritten = rewrite_track_entry_number(a_track, 2)?;

    let duration_ms = match (v_meta.duration_ms, a_meta.duration_ms) {
        (Some(v), Some(a)) => Some(v.max(a)),
        (Some(v), None) => Some(v),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    };

    let info_payload = build_info_payload(duration_ms);
    let mut tracks_payload = Vec::new();
    write_ebml_element(&mut tracks_payload, ID_TRACK_ENTRY, &v_track_rewritten);
    write_ebml_element(&mut tracks_payload, ID_TRACK_ENTRY, &a_track_rewritten);

    let mut out = BufWriter::with_capacity(1024 * 1024, File::create(output_path)?);
    write_ebml_element(&mut out, ID_EBML, &v_meta.ebml_header);

    // Write Segment header with 8-byte unknown-or-patched size; patch exact Segment size at end
    let (seg_id, seg_id_len) = encode_id(ID_SEGMENT);
    out.write_all(&seg_id[..seg_id_len])?;
    let seg_size_pos = out.stream_position()?;
    out.write_all(&encode_size_8byte(0))?;
    let seg_data_start = out.stream_position()?;

    write_ebml_element(&mut out, ID_INFO, &info_payload);
    write_ebml_element(&mut out, ID_TRACKS, &tracks_payload);

    let mut v_stream =
        ClusterBlockStream::new(video_path, v_meta.timescale_ns, v_meta.cluster_offsets, 1)?;
    let mut a_stream =
        ClusterBlockStream::new(audio_path, a_meta.timescale_ns, a_meta.cluster_offsets, 2)?;

    let mut cluster_buf = Vec::<u8>::with_capacity(64 * 1024);
    let mut cur_cluster_ts: Option<i64> = None;

    loop {
        let take_video = match (v_stream.peek(), a_stream.peek()) {
            (Some(vb), Some(ab)) => vb.abs_ts_ms <= ab.abs_ts_ms,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };

        let blk = if take_video {
            v_stream.take_and_advance()?
        } else {
            a_stream.take_and_advance()?
        };
        let Some(blk) = blk else {
            break;
        };

        let need_new_cluster = match cur_cluster_ts {
            None => true,
            Some(cts) => {
                blk.abs_ts_ms < cts
                    || blk.abs_ts_ms - cts > 30_000
                    || cluster_buf.len() > 512 * 1024
            }
        };

        if need_new_cluster {
            if let Some(cts) = cur_cluster_ts {
                flush_cluster(&mut out, cts, &cluster_buf)?;
                cluster_buf.clear();
            }
            cur_cluster_ts = Some(blk.abs_ts_ms.max(0));
        }

        let cts = cur_cluster_ts.unwrap_or(0);
        let rel = i16::try_from(blk.abs_ts_ms - cts).unwrap_or(0);
        encode_mux_block(&mut cluster_buf, &blk, rel);
    }

    if let Some(cts) = cur_cluster_ts
        && !cluster_buf.is_empty()
    {
        flush_cluster(&mut out, cts, &cluster_buf)?;
    }

    out.flush()?;
    let end_pos = out.stream_position()?;
    let seg_payload_len = end_pos.saturating_sub(seg_data_start);
    out.seek(SeekFrom::Start(seg_size_pos))?;
    out.write_all(&encode_size_8byte(seg_payload_len))?;
    out.flush()?;
    Ok(())
}

fn flush_cluster<W: Write>(
    w: &mut W,
    cluster_ts_ms: i64,
    blocks_buf: &[u8],
) -> Result<(), PostError> {
    let ts_u64 = u64::try_from(cluster_ts_ms.max(0)).unwrap_or(0);
    let (ts_bytes, ts_len) = encode_uint_minimal(ts_u64);
    let (_, ts_id_len) = encode_id(ID_TIMESTAMP);
    let (_, ts_sz_len) = encode_vint_size(ts_len as u64);
    let ts_elem_len = ts_id_len + ts_sz_len + ts_len;
    let total_cluster_payload = (ts_elem_len + blocks_buf.len()) as u64;

    let (cl_id, cl_id_len) = encode_id(ID_CLUSTER);
    let (cl_sz, cl_sz_len) = encode_vint_size(total_cluster_payload);
    w.write_all(&cl_id[..cl_id_len])?;
    w.write_all(&cl_sz[..cl_sz_len])?;
    write_ebml_element(w, ID_TIMESTAMP, &ts_bytes[..ts_len]);
    w.write_all(blocks_buf)?;
    Ok(())
}

fn encode_mux_block(dst: &mut Vec<u8>, blk: &MuxBlock, rel_ts: i16) {
    let payload = &blk.raw[blk.payload_start..blk.payload_end];
    let raw_blk_len = 3 + payload.len();

    if blk.is_block_group {
        let (blk_id, blk_id_len) = encode_id(ID_BLOCK);
        let (blk_sz, blk_sz_len) = encode_vint_size(raw_blk_len as u64);
        let grp_len = blk_id_len + blk_sz_len + raw_blk_len + blk.block_group_extras.len();

        let (grp_id, grp_id_len) = encode_id(ID_BLOCK_GROUP);
        let (grp_sz, grp_sz_len) = encode_vint_size(grp_len as u64);
        dst.reserve(grp_id_len + grp_sz_len + grp_len);
        dst.extend_from_slice(&grp_id[..grp_id_len]);
        dst.extend_from_slice(&grp_sz[..grp_sz_len]);
        dst.extend_from_slice(&blk_id[..blk_id_len]);
        dst.extend_from_slice(&blk_sz[..blk_sz_len]);
        dst.push(0x80 | (blk.track_num & 0x7F));
        dst.extend_from_slice(&rel_ts.to_be_bytes());
        dst.extend_from_slice(payload);
        dst.extend_from_slice(&blk.block_group_extras);
    } else {
        let (sb_id, sb_id_len) = encode_id(ID_SIMPLE_BLOCK);
        let (sb_sz, sb_sz_len) = encode_vint_size(raw_blk_len as u64);
        dst.reserve(sb_id_len + sb_sz_len + raw_blk_len);
        dst.extend_from_slice(&sb_id[..sb_id_len]);
        dst.extend_from_slice(&sb_sz[..sb_sz_len]);
        dst.push(0x80 | (blk.track_num & 0x7F));
        dst.extend_from_slice(&rel_ts.to_be_bytes());
        dst.extend_from_slice(payload);
    }
}

fn parse_webm_meta(path: &Path) -> Result<ParsedWebmMeta, PostError> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut f = PosReader::new(BufReader::with_capacity(256 * 1024, file));

    let ebml_hdr = read_ebml_header(&mut f, Some(file_len))?;
    if ebml_hdr.id != ID_EBML {
        return Err(PostError::InvalidContainer(format!(
            "'{}' is not a valid EBML/WebM file",
            path.display()
        )));
    }
    let ebml_len = ebml_hdr
        .data_len
        .ok_or_else(|| PostError::InvalidContainer("unknown EBML header size".into()))?;
    let ebml_header = read_exact_vec(&mut f, ebml_len as usize)?;

    // Locate Segment
    let seg_hdr = loop {
        if f.position() >= file_len {
            return Err(PostError::InvalidContainer("WebM missing Segment".into()));
        }
        let elem = read_ebml_header(&mut f, Some(file_len))?;
        if elem.id == ID_SEGMENT {
            break elem;
        }
        if let Some(len) = elem.data_len {
            f.seek_to(elem.data_offset.saturating_add(len))?;
        } else {
            return Err(PostError::InvalidContainer("WebM missing Segment".into()));
        }
    };

    let seg_end = seg_hdr
        .data_len
        .map_or(file_len, |l| seg_hdr.data_offset.saturating_add(l))
        .min(file_len);
    f.seek_to(seg_hdr.data_offset)?;

    let mut timescale_ns = TARGET_TIMESCALE_NS;
    let mut duration_raw: Option<f64> = None;
    let mut track_entries = Vec::new();
    let mut cluster_offsets = Vec::new();

    while f.position() < seg_end {
        let elem_offset = f.position();
        let elem = read_ebml_header(&mut f, Some(seg_end))?;
        let elem_end = elem
            .data_len
            .map_or(seg_end, |l| elem.data_offset.saturating_add(l))
            .min(seg_end);

        match elem.id {
            ID_INFO => {
                let len = (elem_end - elem.data_offset) as usize;
                let info_buf = read_exact_vec(&mut f, len)?;
                let (ts, dur) = parse_info_bytes(&info_buf)?;
                if let Some(t) = ts {
                    timescale_ns = t;
                }
                if dur.is_some() {
                    duration_raw = dur;
                }
            }
            ID_TRACKS => {
                let len = (elem_end - elem.data_offset) as usize;
                let tracks_buf = read_exact_vec(&mut f, len)?;
                track_entries = parse_tracks_bytes(&tracks_buf)?;
            }
            ID_CLUSTER => {
                cluster_offsets.push(elem_offset);
                f.seek_to(elem_end)?;
            }
            _ => {
                f.seek_to(elem_end)?;
            }
        }
    }

    let duration_ms = duration_raw.map(|d| d * (timescale_ns as f64 / TARGET_TIMESCALE_NS as f64));
    Ok(ParsedWebmMeta {
        ebml_header,
        timescale_ns,
        duration_ms,
        track_entries,
        cluster_offsets,
    })
}

fn parse_info_bytes(buf: &[u8]) -> Result<(Option<u64>, Option<f64>), PostError> {
    let mut pos = 0_usize;
    let mut ts = None;
    let mut dur = None;
    while pos < buf.len() {
        let (id, id_len) = decode_id_slice(&buf[pos..])?;
        let (size_opt, sz_len) = decode_size_slice(&buf[pos + id_len..])?;
        let size = size_opt
            .ok_or_else(|| PostError::InvalidContainer("unknown Info child size".into()))?
            as usize;
        let data_start = pos + id_len + sz_len;
        let data_end = data_start + size;
        if data_end > buf.len() {
            return Err(PostError::InvalidContainer("truncated Info child".into()));
        }
        let payload = &buf[data_start..data_end];
        if id == ID_TIMESCALE {
            ts = Some(slice_uint_be(payload));
        } else if id == ID_DURATION {
            dur = match payload.len() {
                4 => Some(f64::from(f32::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ]))),
                8 => Some(f64::from_be_bytes([
                    payload[0], payload[1], payload[2], payload[3], payload[4], payload[5],
                    payload[6], payload[7],
                ])),
                _ => None,
            };
        }
        pos = data_end;
    }
    Ok((ts, dur))
}

fn parse_tracks_bytes(buf: &[u8]) -> Result<Vec<Vec<u8>>, PostError> {
    let mut pos = 0_usize;
    let mut entries = Vec::new();
    while pos < buf.len() {
        let (id, id_len) = decode_id_slice(&buf[pos..])?;
        let (size_opt, sz_len) = decode_size_slice(&buf[pos + id_len..])?;
        let size = size_opt
            .ok_or_else(|| PostError::InvalidContainer("unknown TrackEntry size".into()))?
            as usize;
        let data_start = pos + id_len + sz_len;
        let data_end = data_start + size;
        if data_end > buf.len() {
            return Err(PostError::InvalidContainer("truncated TrackEntry".into()));
        }
        if id == ID_TRACK_ENTRY {
            entries.push(buf[data_start..data_end].to_vec());
        }
        pos = data_end;
    }
    Ok(entries)
}

fn select_track_entry(entries: &[Vec<u8>], target_type: u64) -> Option<&Vec<u8>> {
    entries.iter().find(|entry| {
        let mut pos = 0_usize;
        while pos < entry.len() {
            let Ok((id, id_len)) = decode_id_slice(&entry[pos..]) else {
                break;
            };
            let Ok((Some(sz), sz_len)) = decode_size_slice(&entry[pos + id_len..]) else {
                break;
            };
            let start = pos + id_len + sz_len;
            let end = start + sz as usize;
            if end > entry.len() {
                break;
            }
            if id == ID_TRACK_TYPE && slice_uint_be(&entry[start..end]) == target_type {
                return true;
            }
            pos = end;
        }
        false
    })
}

fn rewrite_track_entry_number(entry: &[u8], new_num: u8) -> Result<Vec<u8>, PostError> {
    let mut out = Vec::with_capacity(entry.len() + 4);
    let mut pos = 0_usize;
    let mut replaced = false;
    while pos < entry.len() {
        let (id, id_len) = decode_id_slice(&entry[pos..])?;
        let (size_opt, sz_len) = decode_size_slice(&entry[pos + id_len..])?;
        let size = size_opt
            .ok_or_else(|| PostError::InvalidContainer("unknown TrackEntry field size".into()))?
            as usize;
        let start = pos + id_len + sz_len;
        let end = start + size;
        if end > entry.len() {
            return Err(PostError::InvalidContainer(
                "truncated TrackEntry child".into(),
            ));
        }
        if id == ID_TRACK_NUMBER {
            write_ebml_element(&mut out, ID_TRACK_NUMBER, &[new_num]);
            replaced = true;
        } else {
            out.extend_from_slice(&entry[pos..end]);
        }
        pos = end;
    }
    if !replaced {
        write_ebml_element(&mut out, ID_TRACK_NUMBER, &[new_num]);
    }
    Ok(out)
}

fn parse_block_group(
    buf: Vec<u8>,
    cluster_ts_ms: i64,
    timescale_ns: u64,
    target_track: u8,
) -> Result<Option<MuxBlock>, PostError> {
    let mut pos = 0_usize;
    let mut block_span: Option<(usize, usize)> = None;
    let mut extras = Vec::new();
    while pos < buf.len() {
        let (id, id_len) = decode_id_slice(&buf[pos..])?;
        let (size_opt, sz_len) = decode_size_slice(&buf[pos + id_len..])?;
        let size = size_opt
            .ok_or_else(|| PostError::InvalidContainer("unknown BlockGroup child".into()))?
            as usize;
        let start = pos + id_len + sz_len;
        let end = start + size;
        if end > buf.len() {
            return Err(PostError::InvalidContainer(
                "truncated BlockGroup child".into(),
            ));
        }
        if id == ID_BLOCK {
            block_span = Some((start, end));
        } else {
            extras.extend_from_slice(&buf[pos..end]);
        }
        pos = end;
    }

    let Some((blk_start, blk_end)) = block_span else {
        return Ok(None);
    };
    let Some((raw_rel_ts, rest_offset)) = parse_block_prefix(&buf[blk_start..blk_end]) else {
        return Ok(None);
    };
    let scaled_ms = scale_rel_ts(raw_rel_ts, timescale_ns);
    Ok(Some(MuxBlock {
        abs_ts_ms: cluster_ts_ms.saturating_add(scaled_ms),
        is_block_group: true,
        track_num: target_track,
        raw: buf,
        payload_start: blk_start + rest_offset,
        payload_end: blk_end,
        block_group_extras: extras,
    }))
}

fn parse_block_prefix(buf: &[u8]) -> Option<(i16, usize)> {
    let (_, track_vint_len) = decode_size_slice(buf).ok()?;
    if buf.len() < track_vint_len + 3 {
        return None;
    }
    let rel_ts = i16::from_be_bytes([buf[track_vint_len], buf[track_vint_len + 1]]);
    Some((rel_ts, track_vint_len + 2))
}

fn scale_rel_ts(rel_ts: i16, timescale_ns: u64) -> i64 {
    let scaled = (i128::from(rel_ts) * i128::from(timescale_ns)) / i128::from(TARGET_TIMESCALE_NS);
    i64::try_from(scaled).unwrap_or(0)
}

fn build_info_payload(duration_ms: Option<f64>) -> Vec<u8> {
    let mut info = Vec::new();
    let (ts_bytes, ts_len) = encode_uint_minimal(TARGET_TIMESCALE_NS);
    write_ebml_element(&mut info, ID_TIMESCALE, &ts_bytes[..ts_len]);
    if let Some(dur) = duration_ms {
        write_ebml_element(&mut info, ID_DURATION, &dur.to_be_bytes());
    }
    write_ebml_element(&mut info, ID_MUXING_APP, b"ytdlprs");
    write_ebml_element(&mut info, ID_WRITING_APP, b"ytdlprs");
    info
}

fn read_ebml_header<R: Read + Seek>(
    reader: &mut PosReader<R>,
    limit: Option<u64>,
) -> Result<EbmlElement, PostError> {
    let start = reader.position();
    let (id, id_len) = read_vint_id(reader)?;
    let (data_len, sz_len) = read_vint_size(reader)?;
    let data_offset = start + id_len as u64 + sz_len as u64;
    if let Some(lim) = limit
        && let Some(len) = data_len
        && data_offset.saturating_add(len) > lim
    {
        return Err(PostError::InvalidContainer(
            "EBML element extends past container boundary".into(),
        ));
    }
    Ok(EbmlElement {
        id,
        data_offset,
        data_len,
    })
}

fn read_vint_id<R: Read>(r: &mut R) -> Result<(u32, usize), PostError> {
    let mut b0 = [0_u8; 1];
    r.read_exact(&mut b0)?;
    let width = vint_width(b0[0])?;
    if width > 4 {
        return Err(PostError::InvalidContainer("EBML ID > 4 bytes".into()));
    }
    let mut val = u32::from(b0[0]);
    for _ in 1..width {
        let mut b = [0_u8; 1];
        r.read_exact(&mut b)?;
        val = (val << 8) | u32::from(b[0]);
    }
    Ok((val, width))
}

fn vint_size_mask(width: usize) -> u8 {
    if width >= 8 { 0 } else { 0xFF_u8 >> width }
}

fn read_vint_size<R: Read>(r: &mut R) -> Result<(Option<u64>, usize), PostError> {
    let mut b0 = [0_u8; 1];
    r.read_exact(&mut b0)?;
    let width = vint_width(b0[0])?;
    let mask = vint_size_mask(width);
    let mut val = u64::from(b0[0] & mask);
    let mut all_ones = (b0[0] & mask) == mask;
    for _ in 1..width {
        let mut b = [0_u8; 1];
        r.read_exact(&mut b)?;
        if b[0] != 0xFF {
            all_ones = false;
        }
        val = (val << 8) | u64::from(b[0]);
    }
    Ok((if all_ones { None } else { Some(val) }, width))
}

fn decode_id_slice(buf: &[u8]) -> Result<(u32, usize), PostError> {
    if buf.is_empty() {
        return Err(PostError::InvalidContainer(
            "unexpected EOF reading EBML ID".into(),
        ));
    }
    let width = vint_width(buf[0])?;
    if width > 4 || buf.len() < width {
        return Err(PostError::InvalidContainer("truncated EBML ID".into()));
    }
    let mut val = 0_u32;
    for &b in &buf[..width] {
        val = (val << 8) | u32::from(b);
    }
    Ok((val, width))
}

fn decode_size_slice(buf: &[u8]) -> Result<(Option<u64>, usize), PostError> {
    if buf.is_empty() {
        return Err(PostError::InvalidContainer(
            "unexpected EOF reading EBML size".into(),
        ));
    }
    let width = vint_width(buf[0])?;
    if buf.len() < width {
        return Err(PostError::InvalidContainer("truncated EBML size".into()));
    }
    let mask = vint_size_mask(width);
    let mut val = u64::from(buf[0] & mask);
    let mut all_ones = (buf[0] & mask) == mask;
    for &b in &buf[1..width] {
        if b != 0xFF {
            all_ones = false;
        }
        val = (val << 8) | u64::from(b);
    }
    Ok((if all_ones { None } else { Some(val) }, width))
}

fn vint_width(first: u8) -> Result<usize, PostError> {
    if first == 0 {
        return Err(PostError::InvalidContainer("invalid EBML VINT 0x00".into()));
    }
    Ok(first.leading_zeros() as usize + 1)
}

fn read_uint_be<R: Read>(r: &mut R, len: usize) -> Result<u64, PostError> {
    if len > 8 {
        return Err(PostError::InvalidContainer("EBML integer > 8 bytes".into()));
    }
    let mut buf = [0_u8; 8];
    r.read_exact(&mut buf[8 - len..])?;
    Ok(u64::from_be_bytes(buf))
}

fn slice_uint_be(buf: &[u8]) -> u64 {
    let mut val = 0_u64;
    for &b in buf.iter().take(8) {
        val = (val << 8) | u64::from(b);
    }
    val
}

fn read_exact_vec<R: Read>(r: &mut R, len: usize) -> Result<Vec<u8>, PostError> {
    if len > 64 * 1024 * 1024 {
        return Err(PostError::InvalidContainer(
            "WebM element exceeds 64 MiB buffer limit".into(),
        ));
    }
    let mut buf = vec![0_u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn write_ebml_element<W: Write>(w: &mut W, id: u32, payload: &[u8]) {
    let (id_bytes, id_len) = encode_id(id);
    let (sz_bytes, sz_len) = encode_vint_size(payload.len() as u64);
    let _ = w.write_all(&id_bytes[..id_len]);
    let _ = w.write_all(&sz_bytes[..sz_len]);
    let _ = w.write_all(payload);
}

fn encode_id(id: u32) -> ([u8; 4], usize) {
    let bytes = id.to_be_bytes();
    let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(3);
    let len = 4 - first_nz;
    let mut out = [0_u8; 4];
    out[..len].copy_from_slice(&bytes[first_nz..]);
    (out, len)
}

fn encode_vint_size(val: u64) -> ([u8; 8], usize) {
    for width in 1_usize..=8 {
        let data_bits = width * 7;
        let max_val = if data_bits >= 64 {
            u64::MAX - 1
        } else {
            (1_u64 << data_bits) - 2
        };
        if val <= max_val {
            let mut out = [0_u8; 8];
            let mut rem = val;
            for i in (0..width).rev() {
                out[i] = (rem & 0xFF) as u8;
                rem >>= 8;
            }
            out[0] |= 1_u8 << (8 - width);
            return (out, width);
        }
    }
    (encode_size_8byte(val), 8)
}

fn encode_size_8byte(val: u64) -> [u8; 8] {
    let mut bytes = val.to_be_bytes();
    bytes[0] = 0x01;
    bytes
}

fn encode_uint_minimal(val: u64) -> ([u8; 8], usize) {
    if val == 0 {
        return ([0; 8], 1);
    }
    let bytes = val.to_be_bytes();
    let first_nz = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    let len = 8 - first_nz;
    let mut out = [0_u8; 8];
    out[..len].copy_from_slice(&bytes[first_nz..]);
    (out, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn mk_elem(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_ebml_element(&mut out, id, payload);
        out
    }

    fn make_synthetic_webm(track_type: u8, blocks: &[(i64, &[u8])]) -> Vec<u8> {
        let mut ebml = Vec::new();
        ebml.extend_from_slice(&mk_elem(0x4282, b"webm"));

        let (ts_bytes, ts_len) = encode_uint_minimal(1_000_000);
        let info = mk_elem(ID_TIMESCALE, &ts_bytes[..ts_len]);

        let mut track_entry = Vec::new();
        track_entry.extend_from_slice(&mk_elem(ID_TRACK_NUMBER, &[1]));
        track_entry.extend_from_slice(&mk_elem(ID_TRACK_TYPE, &[track_type]));
        let tracks = mk_elem(ID_TRACKS, &mk_elem(ID_TRACK_ENTRY, &track_entry));

        let mut cluster_payload = mk_elem(ID_TIMESTAMP, &[0]);
        for &(ts, data) in blocks {
            let mut blk = vec![0x81]; // track 1
            blk.extend_from_slice(&(ts as i16).to_be_bytes());
            blk.push(0x80); // keyframe flag
            blk.extend_from_slice(data);
            cluster_payload.extend_from_slice(&mk_elem(ID_SIMPLE_BLOCK, &blk));
        }
        let cluster = mk_elem(ID_CLUSTER, &cluster_payload);

        let mut seg_payload = Vec::new();
        seg_payload.extend_from_slice(&mk_elem(ID_INFO, &info));
        seg_payload.extend_from_slice(&tracks);
        seg_payload.extend_from_slice(&cluster);

        let mut file = Vec::new();
        file.extend_from_slice(&mk_elem(ID_EBML, &ebml));
        file.extend_from_slice(&mk_elem(ID_SEGMENT, &seg_payload));
        file
    }

    #[test]
    fn muxes_video_and_audio_webm_with_timestamp_interleaving() {
        let dir = TempDir::new().unwrap();
        let v_path = dir.path().join("v.webm");
        let a_path = dir.path().join("a.webm");
        let out_path = dir.path().join("out.webm");

        let v_bytes = make_synthetic_webm(1, &[(0, b"V0"), (40, b"V40"), (80, b"V80")]);
        let a_bytes = make_synthetic_webm(2, &[(20, b"A20"), (60, b"A60")]);

        std::fs::write(&v_path, v_bytes).unwrap();
        std::fs::write(&a_path, a_bytes).unwrap();

        mux_webm_tracks(&v_path, &a_path, &out_path).unwrap();

        let meta = parse_webm_meta(&out_path).unwrap();
        assert_eq!(meta.track_entries.len(), 2);
        assert_eq!(meta.cluster_offsets.len(), 1);

        let mut stream =
            ClusterBlockStream::new(&out_path, meta.timescale_ns, meta.cluster_offsets, 0).unwrap();

        let mut seen = Vec::new();
        // Inspect raw blocks directly from output Cluster to verify exact interleaved track numbers
        let mut f = PosReader::new(BufReader::new(File::open(&out_path).unwrap()));
        let off = stream.cluster_offsets[0];
        f.seek_to(off).unwrap();
        let cluster_hdr = read_ebml_header(&mut f, None).unwrap();
        let cluster_end = cluster_hdr.data_offset + cluster_hdr.data_len.unwrap();
        f.seek_to(cluster_hdr.data_offset).unwrap();
        while f.position() < cluster_end {
            let elem = read_ebml_header(&mut f, Some(cluster_end)).unwrap();
            let buf = read_exact_vec(&mut f, elem.data_len.unwrap() as usize).unwrap();
            if elem.id == ID_SIMPLE_BLOCK {
                let track = buf[0] & 0x7F;
                let rel_ts = i16::from_be_bytes([buf[1], buf[2]]);
                let frame = String::from_utf8_lossy(&buf[4..]).into_owned();
                seen.push((track, rel_ts, frame));
            }
        }
        let _ = stream.take_and_advance();

        assert_eq!(
            seen,
            vec![
                (1, 0, "V0".into()),
                (2, 20, "A20".into()),
                (1, 40, "V40".into()),
                (2, 60, "A60".into()),
                (1, 80, "V80".into()),
            ]
        );
    }
}
