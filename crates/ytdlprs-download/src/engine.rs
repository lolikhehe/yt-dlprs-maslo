use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;
use ytdlprs_core::{DownloadSelection, Format, Protocol};
use ytdlprs_http::HttpClient;

use crate::dash::download_dash;
use crate::error::DownloadError;
use crate::hls::download_hls;
use crate::http::download_http;
use crate::progress::{ProgressCallback, ProgressEvent};

#[derive(Debug, Clone)]
pub struct DownloadConfig {
    pub connections: usize,
    pub concurrent_fragments: usize,
    pub min_chunk_size: u64,
    pub continue_dl: bool,
    pub no_part: bool,
    pub retries: u32,
    pub fragment_retries: u32,
    pub overwrite: bool,
    pub max_filesize: Option<u64>,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            connections: 8,
            concurrent_fragments: 8,
            min_chunk_size: 2 * 1024 * 1024,
            continue_dl: true,
            no_part: false,
            retries: 10,
            fragment_retries: 10,
            overwrite: true,
            max_filesize: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DownloadOutcome {
    Single {
        path: PathBuf,
        bytes: u64,
    },
    NeedsMerge {
        video_path: PathBuf,
        audio_path: PathBuf,
        final_path: PathBuf,
        total_bytes: u64,
    },
}

pub struct DownloadEngine {
    http: HttpClient,
    config: DownloadConfig,
}

impl DownloadEngine {
    #[must_use]
    pub fn new(http: HttpClient, config: DownloadConfig) -> Self {
        Self { http, config }
    }

    #[must_use]
    pub fn config(&self) -> &DownloadConfig {
        &self.config
    }

    pub async fn download_format(
        &self,
        format: &Format,
        dest_path: &Path,
        progress_cb: Option<&ProgressCallback>,
        cancel: &CancellationToken,
    ) -> Result<u64, DownloadError> {
        if format.needs_decipher {
            return Err(DownloadError::Unsupported(format!(
                "format '{}' requires JS signature deciphering which is not yet supported for this URL",
                format.format_id
            )));
        }

        if let Some(limit) = self.config.max_filesize
            && let Some(actual) = format.effective_filesize()
            && actual > limit
        {
            return Err(DownloadError::FileTooLarge { limit, actual });
        }

        if tokio::fs::try_exists(dest_path).await.unwrap_or(false) && !self.config.overwrite {
            return Err(DownloadError::AlreadyExists(
                dest_path.display().to_string(),
            ));
        }

        let part_path = if self.config.no_part {
            dest_path.to_path_buf()
        } else {
            append_part_suffix(dest_path)
        };

        match &format.protocol {
            Protocol::Http => {
                download_http(
                    &format.url,
                    &format.http_headers,
                    dest_path,
                    &part_path,
                    format.filesize,
                    &self.http,
                    &self.config,
                    progress_cb,
                    cancel,
                )
                .await
            }
            Protocol::Hls => {
                download_hls(
                    &format.url,
                    &format.http_headers,
                    dest_path,
                    &part_path,
                    &self.http,
                    &self.config,
                    progress_cb,
                    cancel,
                )
                .await
            }
            Protocol::Dash => {
                let manifest_url = format.manifest_url.as_deref().unwrap_or(&format.url);
                download_dash(
                    manifest_url,
                    format.dash_representation.as_deref(),
                    &format.http_headers,
                    dest_path,
                    &part_path,
                    &self.http,
                    &self.config,
                    progress_cb,
                    cancel,
                )
                .await
            }
            Protocol::Unknown(p) => Err(DownloadError::Unsupported(format!(
                "unsupported protocol '{p}'"
            ))),
        }
    }

    pub async fn download_selection(
        &self,
        selection: &DownloadSelection,
        final_dest: &Path,
        progress_cb: Option<&ProgressCallback>,
        cancel: &CancellationToken,
    ) -> Result<DownloadOutcome, DownloadError> {
        match selection {
            DownloadSelection::Single(fmt) => {
                let bytes = self
                    .download_format(fmt, final_dest, progress_cb, cancel)
                    .await?;
                Ok(DownloadOutcome::Single {
                    path: final_dest.to_path_buf(),
                    bytes,
                })
            }
            DownloadSelection::Merge { video, audio } => {
                let video_tmp = stem_format_path(final_dest, &video.format_id, &video.ext);
                let audio_tmp = stem_format_path(final_dest, &audio.format_id, &audio.ext);

                // Download video and audio streams concurrently
                let (v_bytes, a_bytes) = tokio::try_join!(
                    self.download_format(video, &video_tmp, progress_cb, cancel),
                    self.download_format(audio, &audio_tmp, progress_cb, cancel),
                )?;

                if let Some(cb) = progress_cb {
                    cb(ProgressEvent::Merging {
                        label: final_dest
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("merge")
                            .to_owned(),
                    });
                }

                Ok(DownloadOutcome::NeedsMerge {
                    video_path: video_tmp,
                    audio_path: audio_tmp,
                    final_path: final_dest.to_path_buf(),
                    total_bytes: v_bytes + a_bytes,
                })
            }
        }
    }
}

fn append_part_suffix(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn stem_format_path(final_dest: &Path, format_id: &str, ext: &str) -> PathBuf {
    let parent = final_dest.parent().unwrap_or_else(|| Path::new(""));
    let stem = final_dest
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    parent.join(format!("{stem}.f{format_id}.{ext}"))
}
