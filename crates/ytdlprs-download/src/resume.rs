use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::DownloadError;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkState {
    pub start: u64,
    pub end: u64,
    pub written: u64,
}

impl ChunkState {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.start + self.written > self.end
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpResumeState {
    pub total_size: u64,
    pub chunks: Vec<ChunkState>,
}

impl HttpResumeState {
    #[must_use]
    pub fn split_range(total_size: u64, num_chunks: usize) -> Self {
        let count = num_chunks.max(1) as u64;
        let base_len = total_size / count;
        let remainder = total_size % count;

        let mut chunks = Vec::with_capacity(count as usize);
        let mut offset = 0_u64;
        for i in 0..count {
            let len = base_len + u64::from(i < remainder);
            if len == 0 {
                continue;
            }
            let end = offset + len - 1;
            chunks.push(ChunkState {
                start: offset,
                end,
                written: 0,
            });
            offset = end + 1;
        }
        Self { total_size, chunks }
    }

    #[must_use]
    pub fn total_written(&self) -> u64 {
        self.chunks.iter().map(|c| c.written).sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FragmentResumeState {
    pub total_fragments: usize,
    pub completed: Vec<bool>,
}

#[must_use]
pub fn state_path_for(part_path: &Path) -> PathBuf {
    let mut os = part_path.as_os_str().to_os_string();
    os.push(".state");
    PathBuf::from(os)
}

#[must_use]
pub fn load_state<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let content = std::fs::read(path).ok()?;
    serde_json::from_slice(&content).ok()
}

pub fn save_state_atomic<T: Serialize>(path: &Path, state: &T) -> Result<(), DownloadError> {
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    let data = serde_json::to_vec(state).map_err(|e| std::io::Error::other(e.to_string()))?;
    std::fs::write(&tmp_path, &data)?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

pub fn remove_state(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub async fn load_state_async<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let content = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&content).ok()
}

pub async fn save_state_atomic_async<T: Serialize>(
    path: &Path,
    state: &T,
) -> Result<(), DownloadError> {
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    let data = serde_json::to_vec(state).map_err(|e| std::io::Error::other(e.to_string()))?;
    tokio::fs::write(&tmp_path, &data).await?;
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        let _ = tokio::fs::remove_file(path).await;
    }
    tokio::fs::rename(&tmp_path, path).await?;
    Ok(())
}

pub async fn remove_state_async(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}
