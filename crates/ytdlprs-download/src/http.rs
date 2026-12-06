use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use ytdlprs_http::HttpClient;

use crate::engine::DownloadConfig;
use crate::error::DownloadError;
use crate::progress::{ProgressCallback, ProgressState};
use crate::resume::{HttpResumeState, load_state, remove_state, save_state_atomic, state_path_for};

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
    let existing_state = if config.continue_dl && part_path.exists() {
        load_state::<HttpResumeState>(&state_path).filter(|s| s.total_size == total_size)
    } else {
        None
    };

    let state = if let Some(s) = existing_state {
        s
    } else {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)?;
        file.set_len(total_size)?;
        let fresh = HttpResumeState::split_range(total_size, chunk_count);
        save_state_atomic(&state_path, &fresh)?;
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

    let shared_state = Arc::new(Mutex::new(state));
    let num_chunks = { shared_state.lock().expect("resume state lock").chunks.len() };

    let mut join_set: JoinSet<Result<(), DownloadError>> = JoinSet::new();

    for chunk_idx in 0..num_chunks {
        let url = url.to_owned();
        let headers = headers.clone();
        let part_path = part_path.to_path_buf();
        let http = http.clone();
        let shared_state = Arc::clone(&shared_state);
        let progress = Arc::clone(&progress);
        let cb = progress_cb.cloned();
        let cancel = cancel.clone();
        let retries = config.retries;

        join_set.spawn(async move {
            download_chunk_with_retries(
                chunk_idx,
                &url,
                &headers,
                &part_path,
                &http,
                &shared_state,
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
                let snapshot = shared_state.lock().expect("resume state lock").clone();
                let _ = save_state_atomic(&state_path, &snapshot);
                return Err(e);
            }
            Err(join_err) => {
                join_set.abort_all();
                let snapshot = shared_state.lock().expect("resume state lock").clone();
                let _ = save_state_atomic(&state_path, &snapshot);
                return Err(DownloadError::Failed(format!(
                    "chunk worker panicked: {join_err}"
                )));
            }
        }
    }

    finalize_part_file(part_path, dest_path, config.overwrite)?;
    remove_state(&state_path);
    progress.emit_finished(progress_cb);
    Ok(total_size)
}

#[allow(clippy::too_many_arguments)]
async fn download_chunk_with_retries(
    chunk_idx: usize,
    url: &str,
    headers: &BTreeMap<String, String>,
    part_path: &Path,
    http: &HttpClient,
    shared_state: &Arc<Mutex<HttpResumeState>>,
    progress: &Arc<ProgressState>,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
    max_retries: u32,
) -> Result<(), DownloadError> {
    let mut attempts = 0_u32;
    loop {
        let (start, end, written) = {
            let guard = shared_state.lock().expect("resume state lock");
            let c = &guard.chunks[chunk_idx];
            (c.start, c.end, c.written)
        };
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
            shared_state,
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
    headers: &BTreeMap<String, String>,
    part_path: &Path,
    start_offset: u64,
    end: u64,
    http: &HttpClient,
    chunk_idx: usize,
    shared_state: &Arc<Mutex<HttpResumeState>>,
    progress: &Arc<ProgressState>,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
) -> Result<(), DownloadError> {
    let file = OpenOptions::new().write(true).open(part_path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    writer.seek(SeekFrom::Start(start_offset))?;

    let mut cursor = start_offset;
    while cursor <= end {
        let slice_end = end.min(cursor.saturating_add(MAX_SINGLE_RANGE_BYTES - 1));
        let expected_remaining = (slice_end - cursor) + 1;
        let (status, _len, mut stream) = http
            .get_range_stream(url, cursor, Some(slice_end), headers, cancel)
            .await?;

        if status != 206 && cursor > 0 {
            return Err(DownloadError::Failed(format!(
                "server returned status {status} instead of 206 Partial Content"
            )));
        }

        let mut written_this_slice = 0_u64;
        while let Some(item) = tokio::select! {
            () = cancel.cancelled() => return Err(DownloadError::Cancelled),
            next = stream.next() => next,
        } {
            let chunk = item.map_err(ytdlprs_http::HttpError::Transport)?;
            let take_len = ((expected_remaining - written_this_slice) as usize).min(chunk.len());
            if take_len == 0 {
                break;
            }
            if let Some(rl) = http.rate_limiter() {
                rl.acquire(take_len).await;
            }
            writer.write_all(&chunk[..take_len])?;
            written_this_slice += take_len as u64;
            {
                let mut guard = shared_state.lock().expect("resume state lock");
                guard.chunks[chunk_idx].written += take_len as u64;
            }
            progress.add_bytes(take_len as u64, progress_cb);
            if written_this_slice >= expected_remaining {
                break;
            }
        }

        if written_this_slice < expected_remaining {
            writer.flush()?;
            return Err(DownloadError::Failed(format!(
                "truncated chunk {chunk_idx}: wrote {written_this_slice} of {expected_remaining}"
            )));
        }
        cursor = slice_end + 1;
    }

    writer.flush()?;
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
    let existing_len = if config.continue_dl && accept_ranges && part_path.exists() {
        std::fs::metadata(part_path).map_or(0, |m| m.len())
    } else {
        0
    };

    if let Some(total) = total_size
        && existing_len >= total
        && existing_len > 0
    {
        finalize_part_file(part_path, dest_path, config.overwrite)?;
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

    let mut writer: BufWriter<File>;
    let mut written_total = existing_len;

    if existing_len > 0 {
        let (status, _len, mut stream) = http
            .get_range_stream(url, existing_len, None, headers, cancel)
            .await?;
        let file = if status == 206 {
            OpenOptions::new().append(true).open(part_path)?
        } else {
            written_total = 0;
            progress.set_downloaded(0);
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(part_path)?
        };
        writer = BufWriter::with_capacity(256 * 1024, file);

        while let Some(item) = tokio::select! {
            () = cancel.cancelled() => return Err(DownloadError::Cancelled),
            next = stream.next() => next,
        } {
            let chunk = item.map_err(ytdlprs_http::HttpError::Transport)?;
            if let Some(limit) = config.max_filesize
                && written_total + chunk.len() as u64 > limit
            {
                drop(writer);
                let _ = std::fs::remove_file(part_path);
                return Err(DownloadError::FileTooLarge {
                    limit,
                    actual: written_total + chunk.len() as u64,
                });
            }
            if let Some(rl) = http.rate_limiter() {
                rl.acquire(chunk.len()).await;
            }
            writer.write_all(&chunk)?;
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
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)?;
        writer = BufWriter::with_capacity(256 * 1024, file);

        while let Some(item) = tokio::select! {
            () = cancel.cancelled() => return Err(DownloadError::Cancelled),
            next = stream.next() => next,
        } {
            let chunk = item.map_err(ytdlprs_http::HttpError::Transport)?;
            if let Some(limit) = config.max_filesize
                && written_total + chunk.len() as u64 > limit
            {
                drop(writer);
                let _ = std::fs::remove_file(part_path);
                return Err(DownloadError::FileTooLarge {
                    limit,
                    actual: written_total + chunk.len() as u64,
                });
            }
            if let Some(rl) = http.rate_limiter() {
                rl.acquire(chunk.len()).await;
            }
            writer.write_all(&chunk)?;
            written_total += chunk.len() as u64;
            progress.add_bytes(chunk.len() as u64, progress_cb);
        }
    }

    writer.flush()?;
    drop(writer);
    finalize_part_file(part_path, dest_path, config.overwrite)?;
    progress.emit_finished(progress_cb);
    Ok(written_total)
}

pub(crate) fn finalize_part_file(
    part_path: &Path,
    dest_path: &Path,
    overwrite: bool,
) -> Result<(), DownloadError> {
    if part_path == dest_path {
        return Ok(());
    }
    if dest_path.exists() {
        if overwrite {
            std::fs::remove_file(dest_path)?;
        } else {
            return Err(DownloadError::AlreadyExists(
                dest_path.display().to_string(),
            ));
        }
    }
    std::fs::rename(part_path, dest_path)?;
    Ok(())
}
