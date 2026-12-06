use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use ytdlprs_core::manifest::dash::{DashRepresentation, DashSegment, parse_dash_mpd};
use ytdlprs_http::{HeaderMap, HttpClient};

use crate::engine::DownloadConfig;
use crate::error::DownloadError;
use crate::http::finalize_part_file_async;
use crate::progress::{ProgressCallback, ProgressState};
use crate::segment_pipeline::{SegmentFetchFuture, run_ordered_segment_pipeline};

#[allow(clippy::too_many_arguments)]
pub async fn download_dash(
    manifest_url: &str,
    rep_opt: Option<&DashRepresentation>,
    headers: &BTreeMap<String, String>,
    dest_path: &Path,
    part_path: &Path,
    http: &HttpClient,
    config: &DownloadConfig,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
) -> Result<u64, DownloadError> {
    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }

    let rep = if let Some(r) = rep_opt {
        r.clone()
    } else {
        let xml = http.get_text(manifest_url, headers, cancel).await?;
        let mut mpd = parse_dash_mpd(&xml, manifest_url)?;
        mpd.representations
            .sort_by_key(|a| std::cmp::Reverse(a.bandwidth.unwrap_or(0)));
        mpd.representations
            .into_iter()
            .next()
            .ok_or_else(|| DownloadError::Failed("DASH MPD contains no representations".into()))?
    };

    if rep.segments.is_empty() {
        return Err(DownloadError::Failed(format!(
            "DASH representation '{}' has 0 segments",
            rep.id
        )));
    }

    let total_segments = rep.segments.len();
    let progress = Arc::new(ProgressState::new(
        dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dash"),
        None,
        Some(total_segments),
    ));
    progress.emit_started(progress_cb);

    let compiled_headers = Arc::new(HttpClient::compile_headers(headers)?);

    let mut async_file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part_path)
        .await?;
    let mut total_written = 0_u64;

    if let Some(init_url) = &rep.init_url {
        let init_bytes = if let Some((start, end)) = rep.init_byte_range {
            http.get_range_bytes_with_headers(init_url, start, end, &compiled_headers, cancel)
                .await?
        } else {
            http.get_bytes_with_headers(init_url, &compiled_headers, cancel)
                .await?
        };
        if let Some(limit) = config.max_filesize
            && init_bytes.len() as u64 > limit
        {
            drop(async_file);
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(DownloadError::FileTooLarge {
                limit,
                actual: init_bytes.len() as u64,
            });
        }
        async_file.write_all(&init_bytes).await?;
        total_written += init_bytes.len() as u64;
        progress.add_bytes(init_bytes.len() as u64, progress_cb);
    }

    let std_file = async_file.into_std().await;
    let segments = Arc::new(rep.segments);
    let frag_retries = config.fragment_retries;

    let written_segments = match run_ordered_segment_pipeline(
        total_segments,
        config.concurrent_fragments,
        total_written,
        config.max_filesize,
        std_file,
        &progress,
        progress_cb,
        cancel,
        |idx| -> SegmentFetchFuture {
            let segments = Arc::clone(&segments);
            let http = http.clone();
            let compiled_headers = Arc::clone(&compiled_headers);
            let cancel = cancel.clone();
            Box::pin(async move {
                fetch_dash_segment_with_retries(
                    &segments[idx],
                    &http,
                    &compiled_headers,
                    frag_retries,
                    &cancel,
                )
                .await
            })
        },
    )
    .await
    {
        Ok(n) => n,
        Err(e) => {
            if matches!(e, DownloadError::FileTooLarge { .. }) {
                let _ = tokio::fs::remove_file(part_path).await;
            }
            return Err(e);
        }
    };

    total_written += written_segments;

    finalize_part_file_async(part_path, dest_path, config.overwrite).await?;
    progress.emit_finished(progress_cb);
    Ok(total_written)
}

async fn fetch_dash_segment_with_retries(
    seg: &DashSegment,
    http: &HttpClient,
    headers: &HeaderMap,
    max_retries: u32,
    cancel: &CancellationToken,
) -> Result<Bytes, DownloadError> {
    let mut attempts = 0_u32;
    loop {
        let res = if let Some((start, end)) = seg.byte_range {
            http.get_range_bytes_with_headers(&seg.url, start, end, headers, cancel)
                .await
        } else {
            http.get_bytes_with_headers(&seg.url, headers, cancel).await
        };

        match res {
            Ok(b) => return Ok(b),
            Err(e) if e.is_retryable() && attempts < max_retries => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}
