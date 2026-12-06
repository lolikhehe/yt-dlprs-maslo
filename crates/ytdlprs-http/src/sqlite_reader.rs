use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::HttpError;

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Int(i64),
    Float(f64),
    Blob(Vec<u8>),
    Text(String),
}

impl SqlValue {
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Blob(b) => Some(b.as_slice()),
            Self::Text(s) => Some(s.as_bytes()),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Text(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }
}

pub struct SqliteTableData {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<SqlValue>>,
}

impl SqliteTableData {
    #[must_use]
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
    }
}

pub struct SqliteDb {
    file: File,
    file_len: u64,
    page_size: usize,
    usable_size: usize,
    wal_file: Option<File>,
    wal_pages: HashMap<u32, u64>,
}

impl SqliteDb {
    pub fn open(db_path: &Path) -> Result<Self, HttpError> {
        let mut file = File::open(db_path)?;
        let file_len = file.seek(SeekFrom::End(0))?;
        if file_len < 100 {
            return Err(HttpError::BrowserCookies(
                "SQLite file smaller than 100-byte header".into(),
            ));
        }

        let mut hdr = [0_u8; 100];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut hdr)?;
        if &hdr[..16] != SQLITE_MAGIC {
            return Err(HttpError::BrowserCookies(
                "invalid SQLite format 3 magic header".into(),
            ));
        }

        let raw_ps = u16::from_be_bytes([hdr[16], hdr[17]]);
        let page_size = if raw_ps == 1 {
            65_536_usize
        } else {
            usize::from(raw_ps)
        };
        if !page_size.is_power_of_two() || !(512..=65_536).contains(&page_size) {
            return Err(HttpError::BrowserCookies(format!(
                "invalid SQLite page size: {page_size}"
            )));
        }

        let reserved = usize::from(hdr[20]);
        let usable_size = page_size.saturating_sub(reserved);
        if usable_size < 480 {
            return Err(HttpError::BrowserCookies(
                "invalid SQLite usable page size".into(),
            ));
        }

        let wal_path = append_wal_suffix(db_path);
        let (wal_file, wal_pages) = if wal_path.is_file() {
            index_wal_overlay(&wal_path, page_size).unwrap_or((None, HashMap::new()))
        } else {
            (None, HashMap::new())
        };

        Ok(Self {
            file,
            file_len,
            page_size,
            usable_size,
            wal_file,
            wal_pages,
        })
    }

    pub fn read_table(&mut self, table_name: &str) -> Result<SqliteTableData, HttpError> {
        let (root, columns) = self.lookup_table(table_name)?;
        let mut rows = Vec::new();
        self.scan_table_btree_with(root, None, |row| {
            rows.push(std::mem::take(row));
        })?;
        Ok(SqliteTableData { columns, rows })
    }

    pub fn scan_table_projected<F>(
        &mut self,
        table_name: &str,
        wanted_cols: &[&str],
        mut on_row: F,
    ) -> Result<Vec<String>, HttpError>
    where
        F: FnMut(&[SqlValue]),
    {
        self.scan_table_projected_with_schema(table_name, wanted_cols, |_, row| on_row(row))
    }

    pub fn scan_table_projected_with_schema<F>(
        &mut self,
        table_name: &str,
        wanted_cols: &[&str],
        mut on_row: F,
    ) -> Result<Vec<String>, HttpError>
    where
        F: FnMut(&[String], &[SqlValue]),
    {
        let (root, columns) = self.lookup_table(table_name)?;
        let mask: Option<Vec<bool>> = if columns.is_empty() {
            None
        } else {
            Some(
                columns
                    .iter()
                    .map(|c| wanted_cols.iter().any(|w| c.eq_ignore_ascii_case(w)))
                    .collect(),
            )
        };
        self.scan_table_btree_with(root, mask.as_deref(), |row| on_row(&columns, row))?;
        Ok(columns)
    }

    fn lookup_table(&mut self, table_name: &str) -> Result<(u32, Vec<String>), HttpError> {
        let mut root_page: Option<u32> = None;
        let mut create_sql: Option<String> = None;
        let schema_mask = [true, true, false, true, true];

        self.scan_table_btree_with(1, Some(&schema_mask), |row| {
            if root_page.is_some() {
                return;
            }
            let kind = row.first().and_then(SqlValue::as_str);
            let name = row.get(1).and_then(SqlValue::as_str);
            if kind == Some("table") && name.is_some_and(|n| n.eq_ignore_ascii_case(table_name)) {
                root_page = row
                    .get(3)
                    .and_then(SqlValue::as_i64)
                    .and_then(|p| u32::try_from(p).ok());
                create_sql = row.get(4).and_then(SqlValue::as_str).map(str::to_owned);
            }
        })?;

        let root = root_page.ok_or_else(|| {
            HttpError::BrowserCookies(format!("table '{table_name}' not found in SQLite schema"))
        })?;
        let columns = create_sql
            .as_deref()
            .map(parse_create_table_columns)
            .unwrap_or_default();
        Ok((root, columns))
    }

    fn read_page_into(&mut self, page_num: u32, buf: &mut Vec<u8>) -> Result<(), HttpError> {
        if page_num == 0 {
            return Err(HttpError::BrowserCookies(
                "SQLite page number cannot be 0".into(),
            ));
        }
        buf.resize(self.page_size, 0);
        if let Some(&wal_offset) = self.wal_pages.get(&page_num)
            && let Some(wal_file) = self.wal_file.as_mut()
        {
            wal_file.seek(SeekFrom::Start(wal_offset))?;
            wal_file.read_exact(buf)?;
            return Ok(());
        }
        let offset = u64::from(page_num - 1) * (self.page_size as u64);
        if offset + (self.page_size as u64) > self.file_len {
            return Err(HttpError::BrowserCookies(format!(
                "SQLite page {page_num} out of bounds"
            )));
        }
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)?;
        Ok(())
    }

    fn scan_table_btree_with<F>(
        &mut self,
        root_page: u32,
        wanted_cols: Option<&[bool]>,
        mut on_row: F,
    ) -> Result<(), HttpError>
    where
        F: FnMut(&mut Vec<SqlValue>),
    {
        let mut stack = vec![root_page];
        let mut visited = HashSet::new();
        let mut page_buf = vec![0_u8; self.page_size];
        let mut overflow_buf = Vec::new();
        let mut ovf_page_buf = Vec::new();
        let mut serial_types = Vec::new();
        let mut row_buf = Vec::new();

        let max_local = self.usable_size.saturating_sub(35);
        let min_local = ((self.usable_size.saturating_sub(12)) * 32 / 255).saturating_sub(23);
        let usable_minus_4 = self.usable_size.saturating_sub(4);

        while let Some(page_num) = stack.pop() {
            if !visited.insert(page_num) {
                return Err(HttpError::BrowserCookies("cycle in SQLite B-tree".into()));
            }
            self.read_page_into(page_num, &mut page_buf)?;
            let hdr_off = if page_num == 1 { 100_usize } else { 0_usize };
            if page_buf.len() < hdr_off + 8 {
                return Err(HttpError::BrowserCookies(
                    "truncated SQLite B-tree page header".into(),
                ));
            }

            let page_type = page_buf[hdr_off];
            let cell_count = usize::from(u16::from_be_bytes([
                page_buf[hdr_off + 3],
                page_buf[hdr_off + 4],
            ]));

            match page_type {
                0x05 => {
                    // Interior table B-tree: 12-byte header (rightmost child at +8..+12)
                    if page_buf.len() < hdr_off + 12 + cell_count * 2 {
                        return Err(HttpError::BrowserCookies(
                            "truncated interior B-tree page".into(),
                        ));
                    }
                    let right_child = u32::from_be_bytes([
                        page_buf[hdr_off + 8],
                        page_buf[hdr_off + 9],
                        page_buf[hdr_off + 10],
                        page_buf[hdr_off + 11],
                    ]);
                    // Push rightmost first so left-to-right order is preserved on LIFO pop.
                    stack.push(right_child);

                    let ptr_base = hdr_off + 12;
                    for i in (0..cell_count).rev() {
                        let cell_off = usize::from(u16::from_be_bytes([
                            page_buf[ptr_base + i * 2],
                            page_buf[ptr_base + i * 2 + 1],
                        ]));
                        if cell_off + 4 > page_buf.len() {
                            return Err(HttpError::BrowserCookies(
                                "interior cell out of bounds".into(),
                            ));
                        }
                        let left_child = u32::from_be_bytes([
                            page_buf[cell_off],
                            page_buf[cell_off + 1],
                            page_buf[cell_off + 2],
                            page_buf[cell_off + 3],
                        ]);
                        stack.push(left_child);
                    }
                }
                0x0D => {
                    // Leaf table B-tree: 8-byte header
                    let ptr_base = hdr_off + 8;
                    if page_buf.len() < ptr_base + cell_count * 2 {
                        return Err(HttpError::BrowserCookies(
                            "truncated leaf B-tree cell array".into(),
                        ));
                    }

                    for i in 0..cell_count {
                        let cell_off = usize::from(u16::from_be_bytes([
                            page_buf[ptr_base + i * 2],
                            page_buf[ptr_base + i * 2 + 1],
                        ]));
                        if cell_off >= page_buf.len() {
                            return Err(HttpError::BrowserCookies(
                                "leaf cell offset out of bounds".into(),
                            ));
                        }
                        let (payload_len_u, l1) = read_varint(&page_buf[cell_off..])?;
                        let (rowid, l2) = read_varint(&page_buf[cell_off + l1..])?;
                        let payload_len = usize::try_from(payload_len_u).map_err(|_| {
                            HttpError::BrowserCookies(
                                "SQLite record exceeds addressable size".into(),
                            )
                        })?;
                        let data_start = cell_off + l1 + l2;

                        let local_len = if payload_len <= max_local {
                            payload_len
                        } else {
                            let k = min_local + ((payload_len - min_local) % usable_minus_4.max(1));
                            if k <= max_local { k } else { min_local }
                        };

                        if data_start + local_len > page_buf.len() {
                            return Err(HttpError::BrowserCookies(
                                "leaf cell payload truncated".into(),
                            ));
                        }

                        let decoded = if local_len == payload_len {
                            decode_record_into(
                                &page_buf[data_start..data_start + local_len],
                                rowid,
                                wanted_cols,
                                &mut serial_types,
                                &mut row_buf,
                            )
                        } else {
                            if data_start + local_len + 4 > page_buf.len() {
                                return Err(HttpError::BrowserCookies(
                                    "missing overflow page pointer".into(),
                                ));
                            }
                            overflow_buf.clear();
                            overflow_buf
                                .reserve(payload_len.saturating_sub(overflow_buf.capacity()));
                            overflow_buf
                                .extend_from_slice(&page_buf[data_start..data_start + local_len]);
                            let mut ovf_page = u32::from_be_bytes([
                                page_buf[data_start + local_len],
                                page_buf[data_start + local_len + 1],
                                page_buf[data_start + local_len + 2],
                                page_buf[data_start + local_len + 3],
                            ]);
                            let mut ovf_hops = 0_usize;
                            while overflow_buf.len() < payload_len && ovf_page != 0 {
                                ovf_hops += 1;
                                if ovf_hops > 4096 {
                                    return Err(HttpError::BrowserCookies(
                                        "overflow chain limit exceeded".into(),
                                    ));
                                }
                                self.read_page_into(ovf_page, &mut ovf_page_buf)?;
                                let next_ovf = u32::from_be_bytes([
                                    ovf_page_buf[0],
                                    ovf_page_buf[1],
                                    ovf_page_buf[2],
                                    ovf_page_buf[3],
                                ]);
                                let remaining = payload_len - overflow_buf.len();
                                let take = remaining.min(usable_minus_4);
                                overflow_buf.extend_from_slice(&ovf_page_buf[4..4 + take]);
                                ovf_page = next_ovf;
                            }
                            decode_record_into(
                                &overflow_buf,
                                rowid,
                                wanted_cols,
                                &mut serial_types,
                                &mut row_buf,
                            )
                        };

                        if decoded.is_ok() {
                            on_row(&mut row_buf);
                        }
                    }
                }
                _ => {
                    return Err(HttpError::BrowserCookies(format!(
                        "unexpected SQLite page type 0x{page_type:02X}"
                    )));
                }
            }
        }
        Ok(())
    }
}

fn append_wal_suffix(db_path: &Path) -> std::path::PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    std::path::PathBuf::from(os)
}

fn index_wal_overlay(
    wal_path: &Path,
    expected_page_size: usize,
) -> Option<(Option<File>, HashMap<u32, u64>)> {
    let file = File::open(wal_path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 32 {
        return None;
    }
    let mut reader = BufReader::new(file);
    let mut hdr = [0_u8; 32];
    reader.read_exact(&mut hdr).ok()?;
    let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    if magic != 0x377F_0682 && magic != 0x377F_0683 {
        return None;
    }
    let wal_ps = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    if wal_ps != expected_page_size {
        return None;
    }
    let salt1 = [hdr[16], hdr[17], hdr[18], hdr[19]];
    let salt2 = [hdr[20], hdr[21], hdr[22], hdr[23]];

    let frame_size = 24_u64 + (expected_page_size as u64);
    let mut map = HashMap::new();
    let mut uncommitted: Vec<(u32, u64)> = Vec::new();
    let mut pos = 32_u64;
    let mut fh = [0_u8; 24];

    while pos + frame_size <= file_len {
        reader.read_exact(&mut fh).ok()?;
        if fh[8..12] != salt1 || fh[12..16] != salt2 {
            break;
        }
        let pgno = u32::from_be_bytes([fh[0], fh[1], fh[2], fh[3]]);
        let db_size_after_commit = u32::from_be_bytes([fh[4], fh[5], fh[6], fh[7]]);
        let data_offset = pos + 24;
        uncommitted.push((pgno, data_offset));
        if db_size_after_commit > 0 {
            for (p, off) in uncommitted.drain(..) {
                map.insert(p, off);
            }
        }
        reader
            .seek_relative(i64::try_from(expected_page_size).ok()?)
            .ok()?;
        pos += frame_size;
    }

    if map.is_empty() {
        Some((None, map))
    } else {
        Some((Some(reader.into_inner()), map))
    }
}

fn read_varint(buf: &[u8]) -> Result<(u64, usize), HttpError> {
    let mut val = 0_u64;
    for (idx, &b) in buf.iter().take(9).enumerate() {
        if idx == 8 {
            val = (val << 8) | u64::from(b);
            return Ok((val, 9));
        }
        val = (val << 7) | u64::from(b & 0x7F);
        if (b & 0x80) == 0 {
            return Ok((val, idx + 1));
        }
    }
    Err(HttpError::BrowserCookies("truncated SQLite varint".into()))
}

fn decode_record_into(
    payload: &[u8],
    _rowid: u64,
    wanted_cols: Option<&[bool]>,
    serial_types: &mut Vec<u64>,
    values: &mut Vec<SqlValue>,
) -> Result<(), HttpError> {
    let (hdr_len_u, mut hdr_pos) = read_varint(payload)?;
    let hdr_len = usize::try_from(hdr_len_u)
        .map_err(|_| HttpError::BrowserCookies("invalid SQLite record header length".into()))?;
    if hdr_len > payload.len() {
        return Err(HttpError::BrowserCookies(
            "SQLite record header exceeds payload".into(),
        ));
    }

    serial_types.clear();
    while hdr_pos < hdr_len {
        let (st, n) = read_varint(&payload[hdr_pos..hdr_len])?;
        serial_types.push(st);
        hdr_pos += n;
    }

    let mut data_pos = hdr_len;
    values.clear();
    if values.capacity() < serial_types.len() {
        values.reserve(serial_types.len() - values.capacity());
    }

    for (col_idx, &st) in serial_types.iter().enumerate() {
        let wanted = wanted_cols.is_none_or(|mask| mask.get(col_idx).copied().unwrap_or(false));
        let val = match st {
            0 => SqlValue::Null,
            1 => {
                let slice = take_slice(payload, &mut data_pos, 1)?;
                SqlValue::Int(i64::from(slice[0].cast_signed()))
            }
            2 => {
                let slice = take_slice(payload, &mut data_pos, 2)?;
                SqlValue::Int(i64::from(i16::from_be_bytes([slice[0], slice[1]])))
            }
            3 => {
                let slice = take_slice(payload, &mut data_pos, 3)?;
                let sign_ext = if (slice[0] & 0x80) != 0 { 0xFF } else { 0x00 };
                SqlValue::Int(i64::from(i32::from_be_bytes([
                    sign_ext, slice[0], slice[1], slice[2],
                ])))
            }
            4 => {
                let slice = take_slice(payload, &mut data_pos, 4)?;
                SqlValue::Int(i64::from(i32::from_be_bytes([
                    slice[0], slice[1], slice[2], slice[3],
                ])))
            }
            5 => {
                let slice = take_slice(payload, &mut data_pos, 6)?;
                let sign_ext = if (slice[0] & 0x80) != 0 { 0xFF } else { 0x00 };
                SqlValue::Int(i64::from_be_bytes([
                    sign_ext, sign_ext, slice[0], slice[1], slice[2], slice[3], slice[4], slice[5],
                ]))
            }
            6 => {
                let slice = take_slice(payload, &mut data_pos, 8)?;
                SqlValue::Int(i64::from_be_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ]))
            }
            7 => {
                let slice = take_slice(payload, &mut data_pos, 8)?;
                SqlValue::Float(f64::from_be_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ]))
            }
            8 => SqlValue::Int(0),
            9 => SqlValue::Int(1),
            n if n >= 12 && n % 2 == 0 => {
                let len = usize::try_from((n - 12) / 2).unwrap_or(0);
                let slice = take_slice(payload, &mut data_pos, len)?;
                if wanted {
                    SqlValue::Blob(slice.to_vec())
                } else {
                    SqlValue::Null
                }
            }
            n if n >= 13 => {
                let len = usize::try_from((n - 13) / 2).unwrap_or(0);
                let slice = take_slice(payload, &mut data_pos, len)?;
                if wanted {
                    SqlValue::Text(String::from_utf8_lossy(slice).into_owned())
                } else {
                    SqlValue::Null
                }
            }
            _ => SqlValue::Null,
        };
        values.push(val);
    }

    Ok(())
}

fn take_slice<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], HttpError> {
    if *pos + len > buf.len() {
        return Err(HttpError::BrowserCookies(
            "truncated SQLite column value".into(),
        ));
    }
    let slice = &buf[*pos..*pos + len];
    *pos += len;
    Ok(slice)
}

#[must_use]
pub fn parse_create_table_columns(sql: &str) -> Vec<String> {
    let Some(open) = sql.find('(') else {
        return Vec::new();
    };
    let Some(close) = sql.rfind(')') else {
        return Vec::new();
    };
    if close <= open {
        return Vec::new();
    }
    let body = &sql[open + 1..close];
    let mut cols = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0_usize;

    for (idx, ch) in body.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if let Some(name) = extract_col_name(&body[start..idx]) {
                    cols.push(name);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if let Some(name) = extract_col_name(&body[start..]) {
        cols.push(name);
    }
    cols
}

fn extract_col_name(def: &str) -> Option<String> {
    let trimmed = def.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    for kw in ["PRIMARY ", "UNIQUE ", "CHECK ", "FOREIGN ", "CONSTRAINT "] {
        if upper.starts_with(kw) {
            return None;
        }
    }
    let first = trimmed.split_whitespace().next()?;
    let clean = first.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn encode_varint(mut v: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            bytes.push(b);
            if v == 0 {
                break;
            }
        }
        bytes.reverse();
        for i in 0..bytes.len().saturating_sub(1) {
            bytes[i] |= 0x80;
        }
        bytes
    }

    fn encode_record(vals: &[SqlValue]) -> Vec<u8> {
        let mut st_buf = Vec::new();
        let mut data_buf = Vec::new();
        for v in vals {
            match v {
                SqlValue::Null => st_buf.extend_from_slice(&encode_varint(0)),
                SqlValue::Int(0) => st_buf.extend_from_slice(&encode_varint(8)),
                SqlValue::Int(1) => st_buf.extend_from_slice(&encode_varint(9)),
                SqlValue::Int(i) => {
                    st_buf.extend_from_slice(&encode_varint(6));
                    data_buf.extend_from_slice(&i.to_be_bytes());
                }
                SqlValue::Text(s) => {
                    let b = s.as_bytes();
                    st_buf.extend_from_slice(&encode_varint(13 + (b.len() as u64) * 2));
                    data_buf.extend_from_slice(b);
                }
                SqlValue::Blob(b) => {
                    st_buf.extend_from_slice(&encode_varint(12 + (b.len() as u64) * 2));
                    data_buf.extend_from_slice(b);
                }
                SqlValue::Float(f) => {
                    st_buf.extend_from_slice(&encode_varint(7));
                    data_buf.extend_from_slice(&f.to_be_bytes());
                }
            }
        }
        let hdr_len_len = encode_varint((st_buf.len() + 1) as u64).len();
        let total_hdr = encode_varint((st_buf.len() + hdr_len_len) as u64);
        let mut rec = Vec::new();
        rec.extend_from_slice(&total_hdr);
        rec.extend_from_slice(&st_buf);
        rec.extend_from_slice(&data_buf);
        rec
    }

    fn build_leaf_page(page_size: usize, is_page1: bool, records: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let mut page = vec![0_u8; page_size];
        let hdr_off = if is_page1 {
            page[..16].copy_from_slice(SQLITE_MAGIC);
            page[16..18].copy_from_slice(&(page_size as u16).to_be_bytes());
            100_usize
        } else {
            0_usize
        };
        page[hdr_off] = 0x0D;
        page[hdr_off + 3..hdr_off + 5].copy_from_slice(&(records.len() as u16).to_be_bytes());

        let mut content_end = page_size;
        let ptr_base = hdr_off + 8;
        for (i, (rowid, rec)) in records.iter().enumerate() {
            let mut cell = Vec::new();
            cell.extend_from_slice(&encode_varint(rec.len() as u64));
            cell.extend_from_slice(&encode_varint(*rowid));
            cell.extend_from_slice(rec);
            content_end -= cell.len();
            page[content_end..content_end + cell.len()].copy_from_slice(&cell);
            page[ptr_base + i * 2..ptr_base + i * 2 + 2]
                .copy_from_slice(&(content_end as u16).to_be_bytes());
        }
        page
    }

    #[test]
    fn reads_sqlite_schema_and_table_rows() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("cookies.sqlite");
        let ps = 4096_usize;

        let schema_rec = encode_record(&[
            SqlValue::Text("table".into()),
            SqlValue::Text("moz_cookies".into()),
            SqlValue::Text("moz_cookies".into()),
            SqlValue::Int(2),
            SqlValue::Text(
                "CREATE TABLE moz_cookies (id INTEGER PRIMARY KEY, name TEXT, value TEXT, host TEXT, isSecure INTEGER)"
                    .into(),
            ),
        ]);
        let page1 = build_leaf_page(ps, true, &[(1, schema_rec)]);

        let row1 = encode_record(&[
            SqlValue::Int(1),
            SqlValue::Text("PREF".into()),
            SqlValue::Text("tz=UTC".into()),
            SqlValue::Text(".youtube.com".into()),
            SqlValue::Int(1),
        ]);
        let page2 = build_leaf_page(ps, false, &[(1, row1)]);

        let mut db_bytes = Vec::with_capacity(ps * 2);
        db_bytes.extend_from_slice(&page1);
        db_bytes.extend_from_slice(&page2);
        std::fs::write(&db_path, db_bytes).unwrap();

        let mut db = SqliteDb::open(&db_path).unwrap();
        let tbl = db.read_table("moz_cookies").unwrap();
        assert_eq!(tbl.columns, vec!["id", "name", "value", "host", "isSecure"]);
        assert_eq!(tbl.rows.len(), 1);
        assert_eq!(tbl.rows[0][1].as_str(), Some("PREF"));
        assert_eq!(tbl.rows[0][2].as_str(), Some("tz=UTC"));
        assert_eq!(tbl.rows[0][3].as_str(), Some(".youtube.com"));
        assert_eq!(tbl.rows[0][4].as_i64(), Some(1));
    }
}
