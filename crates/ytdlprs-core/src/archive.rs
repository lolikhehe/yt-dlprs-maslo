use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use crate::error::CoreError;

#[derive(Debug, Default)]
pub struct DownloadArchive {
    path: Option<PathBuf>,
    entries: HashSet<String>,
}

impl DownloadArchive {
    #[must_use]
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let path = path.as_ref().to_path_buf();
        let mut entries = HashSet::new();

        if path.exists() {
            let file = File::open(&path)?;
            if let Ok(meta) = file.metadata() {
                let est = (meta.len() / 24) as usize;
                entries.reserve(est);
            }
            let mut reader = BufReader::new(file);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((extractor, id)) = split_archive_line(trimmed) {
                    entries.insert(make_key(extractor, id));
                }
            }
        }

        Ok(Self {
            path: Some(path),
            entries,
        })
    }

    #[must_use]
    pub fn contains(&self, extractor: &str, id: &str) -> bool {
        let needed = extractor.len() + 1 + id.len();
        if needed <= 128 {
            let mut buf = [0u8; 128];
            for (dst, &src) in buf[..extractor.len()].iter_mut().zip(extractor.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            buf[extractor.len()] = b' ';
            buf[extractor.len() + 1..needed].copy_from_slice(id.as_bytes());
            if let Ok(key) = std::str::from_utf8(&buf[..needed]) {
                return self.entries.contains(key);
            }
        }
        let key = make_key(extractor, id);
        self.entries.contains(&key)
    }

    pub fn record(&mut self, extractor: &str, id: &str) -> Result<(), CoreError> {
        if self.contains(extractor, id) {
            return Ok(());
        }
        let key = make_key(extractor, id);

        if let Some(path) = &self.path {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let mut file = OpenOptions::new().create(true).append(true).open(path)?;
            writeln!(file, "{key}")?;
            file.flush()?;
        }

        self.entries.insert(key);
        Ok(())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn make_key(extractor: &str, id: &str) -> String {
    format!("{} {}", extractor.to_ascii_lowercase(), id)
}

fn split_archive_line(line: &str) -> Option<(&str, &str)> {
    let mut parts = line.split_whitespace();
    let extractor = parts.next()?;
    let id = parts.next()?;
    Some((extractor, id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn archive_round_trip() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();

        let mut archive = DownloadArchive::load(&path).unwrap();
        assert!(!archive.contains("YouTube", "dQw4w9WgXcQ"));
        archive.record("YouTube", "dQw4w9WgXcQ").unwrap();
        assert!(archive.contains("youtube", "dQw4w9WgXcQ"));
        // Idempotent second insert
        archive.record("youtube", "dQw4w9WgXcQ").unwrap();
        assert_eq!(archive.len(), 1);

        let reloaded = DownloadArchive::load(&path).unwrap();
        assert!(reloaded.contains("YouTube", "dQw4w9WgXcQ"));
        assert_eq!(reloaded.len(), 1);
    }
}
