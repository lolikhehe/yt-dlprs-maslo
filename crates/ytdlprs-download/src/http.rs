use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::StreamExt;
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use ytdlprs_http::{HeaderMap, HttpClient};

use crate::engine::DownloadConfig;
use crate::error::DownloadError;
use crate::progress::{ProgressCallback, ProgressState};
use crate::resume::{
    ChunkState, HttpResumeState, load_state_async, remove_state_async, save_state_atomic_async,
    state_path_for,
};

#[allow(clippy::too_many_arguments)]
pub async fn download_http(
    url: &str,
    headers: &BTreeMap<String, String>,
    dest_path: &Path,
    part_path: &Path,
    known_size: Option<u64>,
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

    let mut head = http.head(url, headers, cancel).await.ok();
    if head
        .as_ref()
        .is_none_or(|h| !h.accept_ranges || h.content_length.is_none())
        && let Ok(probed) = http.probe_range(url, headers, cancel).await
    {
        head = Some(probed);
    }

    let total_size = head.as_ref().and_then(|h| h.content_length).or(known_size);
    let accept_ranges = head.as_ref().is_some_and(|h| h.accept_ranges);

    if let Some(limit) = config.max_filesize
        && let Some(actual) = total_size
        && actual > limit
    {
        return Err(DownloadError::FileTooLarge { limit, actual });
    }

    let effective_url = head
        .as_ref()
        .map_or(url, |h| h.final_url.as_str())
        .to_owned();

    if accept_ranges
        && let Some(size) = total_size
        && size > 0
    {
        let chunk_count = if size >= config.min_chunk_size && config.connections > 1 {
            config.connections
        } else {
            1
        };
        return download_http_ranged(
            &effective_url,
            headers,
            dest_path,
            part_path,
            size,
            chunk_count,
            http,
            config,
            progress_cb,
            cancel,
        )
        .await;
    }

    download_http_single(
        &effective_url,
        headers,
        dest_path,
        part_path,
        total_size,
        accept_ranges,
        http,
        config,
        progress_cb,
        cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn download_http_ranged(
    url: &str,
    headers: &BTreeMap<String, String>,
    dest_path: &Path,
    part_path: &Path,
    total_size: u64,
    chunk_count: usize,
    http: &HttpClient,
    config: &DownloadConfig,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
) -> Result<u64, DownloadError> {
    let state_path = state_path_for(part_path);
    let existing_state =
        if config.continue_dl && tokio::fs::try_exists(part_path).await.unwrap_or(false) {
            load_state_async::<HttpResumeState>(&state_path)
                .await
                .filter(|s| s.total_size == total_size)
        } else {
            None
        };

    let state = if let Some(s) = existing_state {
        s
    } else {
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .await?;
        file.set_len(total_size).await?;
        let fresh = HttpResumeState::split_range(total_size, chunk_count);
        save_state_atomic_async(&state_path, &fresh).await?;
        fresh
    };

    let already_written = state.total_written();
    let progress = Arc::new(ProgressState::new(
        dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download"),
        Some(total_size),
        None,
    ));
    progress.set_downloaded(already_written);
    progress.emit_started(progress_cb);

    let chunk_bounds: Arc<[(u64, u64)]> = state.chunks.iter().map(|c| (c.start, c.end)).collect();
    let chunk_written: Arc<[AtomicU64]> = state
        .chunks
        .iter()
        .map(|c| AtomicU64::new(c.written))
        .collect();
    let num_chunks = chunk_bounds.len();

    let compiled_headers = Arc::new(HttpClient::compile_headers(headers)?);
    let shared_url: Arc<str> = Arc::from(url);
    let shared_part_path: Arc<Path> = Arc::from(part_path);

    let mut join_set: JoinSet<Result<(), DownloadError>> = JoinSet::new();

    for chunk_idx in 0..num_chunks {
        let url = Arc::clone(&shared_url);
        let compiled_headers = Arc::clone(&compiled_headers);
        let part_path = Arc::clone(&shared_part_path);
        let http = http.clone();
        let chunk_bounds = Arc::clone(&chunk_bounds);
        let chunk_written = Arc::clone(&chunk_written);
        let progress = Arc::clone(&progress);
        let cb = progress_cb.cloned();
        let cancel = cancel.clone();
        let retries = config.retries;

        join_set.spawn(async move {
            download_chunk_with_retries(
                chunk_idx,
                &url,
                &compiled_headers,
                &part_path,
                &http,
                &chunk_bounds,
                &chunk_written,
                &progress,
                cb.as_ref(),
                &cancel,
                retries,
            )
            .await
        });
    }

    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                let snapshot = snapshot_resume_state(total_size, &chunk_bounds, &chunk_written);
                let _ = save_state_atomic_async(&state_path, &snapshot).await;
                return Err(e);
            }
            Err(join_err) => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                let snapshot = snapshot_resume_state(total_size, &chunk_bounds, &chunk_written);
                let _ = save_state_atomic_async(&state_path, &snapshot).await;
                return Err(DownloadError::Failed(format!(
                    "chunk worker panicked: {join_err}"
                )));
            }
        }
    }

    finalize_part_file_async(part_path, dest_path, config.overwrite).await?;
    remove_state_async(&state_path).await;
    progress.emit_finished(progress_cb);
    Ok(total_size)
}

fn snapshot_resume_state(
    total_size: u64,
    bounds: &[(u64, u64)],
    written: &[AtomicU64],
) -> HttpResumeState {
    let chunks = bounds
        .iter()
        .zip(written.iter())
        .map(|(&(start, end), w)| ChunkState {
            start,
            end,
            written: w.load(Ordering::Relaxed),
        })
        .collect();
    HttpResumeState { total_size, chunks }
}

#[allow(clippy::too_many_arguments)]
async fn download_chunk_with_retries(
    chunk_idx: usize,
    url: &str,
    headers: &HeaderMap,
    part_path: &Path,
    http: &HttpClient,
    chunk_bounds: &[(u64, u64)],
    chunk_written: &[AtomicU64],
    progress: &Arc<ProgressState>,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
    max_retries: u32,
) -> Result<(), DownloadError> {
    let (start, end) = chunk_bounds[chunk_idx];
    let mut attempts = 0_u32;
    loop {
        let written = chunk_written[chunk_idx].load(Ordering::Relaxed);
        if start + written > end {
            return Ok(());
        }

        let current_offset = start + written;
        let res = stream_range_to_file(
            url,
            headers,
            part_path,
            current_offset,
            end,
            http,
            chunk_idx,
            &chunk_written[chunk_idx],
            progress,
            progress_cb,
            cancel,
        )
        .await;

        match res {
            Ok(()) => return Ok(()),
            Err(DownloadError::Cancelled) => return Err(DownloadError::Cancelled),
            Err(err) => {
                if attempts >= max_retries {
                    return Err(err);
                }
                attempts += 1;
                tracing::debug!(chunk_idx, attempts, error = %err, "retrying HTTP range chunk");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
}

const MAX_SINGLE_RANGE_BYTES: u64 = 10 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
async fn stream_range_to_file(
    url: &str,
    headers: &HeaderMap,
    part_path: &Path,
    start_offset: u64,
    end: u64,
    http: &HttpClient,
    chunk_idx: usize,
    chunk_written: &AtomicU64,
    progress: &Arc<ProgressState>,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
) -> Result<(), DownloadError> {
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(part_path)
        .await?;
    let mut writer = BufWriter::with_capacity(512 * 1024, file);
    writer.seek(SeekFrom::Start(start_offset)).await?;

    let mut cursor = start_offset;
    while cursor <= end {
        let slice_end = end.min(cursor.saturating_add(MAX_SINGLE_RANGE_BYTES - 1));
        let expected_remaining = (slice_end - cursor) + 1;
        let (status, _len, mut stream) = http
            .get_range_stream_with_headers(url, cursor, Some(slice_end), headers, cancel)
            .await?;

        if status != 206 && cursor > 0 {
            return Err(DownloadError::Failed(format!(
                "server returned status {status} instead of 206 Partial Content"
            )));
        }

        let mut written_this_slice = 0_u64;
        while let Some(item) = tokio::select! {
            () = cancel.cancelled() => {
                let _ = writer.flush().await;
                return Err(DownloadError::Cancelled);
            }
            next = stream.next() => next,
        } {
            let chunk = match item {
                Ok(c) => c,
                Err(e) => {
                    let _ = writer.flush().await;
                    return Err(ytdlprs_http::HttpError::Transport(e).into());
                }
            };
            let take_len = ((expected_remaining - written_this_slice) as usize).min(chunk.len());
            if take_len == 0 {
                break;
            }
            if let Some(rl) = http.rate_limiter() {
                rl.acquire(take_len).await;
            }
            writer.write_all(&chunk[..take_len]).await?;
            written_this_slice += take_len as u64;
            chunk_written.fetch_add(take_len as u64, Ordering::Relaxed);
            progress.add_bytes(take_len as u64, progress_cb);
            if written_this_slice >= expected_remaining {
                break;
            }
        }

        if written_this_slice < expected_remaining {
            writer.flush().await?;
            return Err(DownloadError::Failed(format!(
                "truncated chunk {chunk_idx}: wrote {written_this_slice} of {expected_remaining}"
            )));
        }
        cursor = slice_end + 1;
    }

    writer.flush().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn download_http_single(
    url: &str,
    headers: &BTreeMap<String, String>,
    dest_path: &Path,
    part_path: &Path,
    total_size: Option<u64>,
    accept_ranges: bool,
    http: &HttpClient,
    config: &DownloadConfig,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
) -> Result<u64, DownloadError> {
    let existing_len = if config.continue_dl
        && accept_ranges
        && tokio::fs::try_exists(part_path).await.unwrap_or(false)
    {
        tokio::fs::metadata(part_path).await.map_or(0, |m| m.len())
    } else {
        0
    };

    if let Some(total) = total_size
        && existing_len >= total
        && existing_len > 0
    {
        finalize_part_file_async(part_path, dest_path, config.overwrite).await?;
        return Ok(total);
    }

    let progress = Arc::new(ProgressState::new(
        dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download"),
        total_size,
        None,
    ));
    progress.set_downloaded(existing_len);
    progress.emit_started(progress_cb);

    let mut writer: BufWriter<tokio::fs::File>;
    let mut written_total = existing_len;

    if existing_len > 0 {
        let (status, _len, mut stream) = http
            .get_range_stream(url, existing_len, None, headers, cancel)
            .await?;
        let file = if status == 206 {
            tokio::fs::OpenOptions::new()
                .append(true)
                .open(part_path)
                .await?
        } else {
            written_total = 0;
            progress.set_downloaded(0);
            tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(part_path)
                .await?
        };
        writer = BufWriter::with_capacity(512 * 1024, file);

        while let Some(item) = tokio::select! {
            () = cancel.cancelled() => return Err(DownloadError::Cancelled),
            next = stream.next() => next,
        } {
            let chunk = item.map_err(ytdlprs_http::HttpError::Transport)?;
            if let Some(limit) = config.max_filesize
                && written_total + chunk.len() as u64 > limit
            {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(DownloadError::FileTooLarge {
                    limit,
                    actual: written_total + chunk.len() as u64,
                });
            }
            if let Some(rl) = http.rate_limiter() {
                rl.acquire(chunk.len()).await;
            }
            writer.write_all(&chunk).await?;
            written_total += chunk.len() as u64;
            progress.add_bytes(chunk.len() as u64, progress_cb);
        }
    } else {
        let (len_opt, mut stream) = http.get_stream(url, headers, cancel).await?;
        if let Some(limit) = config.max_filesize
            && let Some(actual) = len_opt
            && actual > limit
        {
            return Err(DownloadError::FileTooLarge { limit, actual });
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .await?;
        writer = BufWriter::with_capacity(512 * 1024, file);

        while let Some(item) = tokio::select! {
            () = cancel.cancelled() => return Err(DownloadError::Cancelled),
            next = stream.next() => next,
        } {
            let chunk = item.map_err(ytdlprs_http::HttpError::Transport)?;
            if let Some(limit) = config.max_filesize
                && written_total + chunk.len() as u64 > limit
            {
                drop(writer);
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(DownloadError::FileTooLarge {
                    limit,
                    actual: written_total + chunk.len() as u64,
                });
            }
            if let Some(rl) = http.rate_limiter() {
                rl.acquire(chunk.len()).await;
            }
            writer.write_all(&chunk).await?;
            written_total += chunk.len() as u64;
            progress.add_bytes(chunk.len() as u64, progress_cb);
        }
    }

    writer.flush().await?;
    drop(writer);
    finalize_part_file_async(part_path, dest_path, config.overwrite).await?;
    progress.emit_finished(progress_cb);
    Ok(written_total)
}

pub(crate) async fn finalize_part_file_async(
    part_path: &Path,
    dest_path: &Path,
    overwrite: bool,
) -> Result<(), DownloadError> {
    if part_path == dest_path {
        return Ok(());
    }
    if tokio::fs::try_exists(dest_path).await.unwrap_or(false) {
        if overwrite {
            tokio::fs::remove_file(dest_path).await?;
        } else {
            return Err(DownloadError::AlreadyExists(
                dest_path.display().to_string(),
            ));
        }
    }
    tokio::fs::rename(part_path, dest_path).await?;
    Ok(())
}
