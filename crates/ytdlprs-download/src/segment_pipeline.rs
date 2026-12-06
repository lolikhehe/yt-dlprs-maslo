use std::collections::BTreeMap;
use std::fs::File;
use std::future::Future;
use std::io::{BufWriter, Write};
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::error::DownloadError;
use crate::progress::{ProgressCallback, ProgressState};

pub type SegmentFetchFuture = Pin<Box<dyn Future<Output = Result<Bytes, DownloadError>> + Send>>;

#[allow(clippy::too_many_arguments)]
pub async fn run_ordered_segment_pipeline<F>(
    total_segments: usize,
    concurrency: usize,
    initial_bytes: u64,
    max_filesize: Option<u64>,
    writer: &mut BufWriter<File>,
    progress: &Arc<ProgressState>,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
    make_fetch: F,
) -> Result<u64, DownloadError>
where
    F: FnMut(usize) -> SegmentFetchFuture,
{
    let workers = concurrency.clamp(1, 32);
    run_bounded_window(
        total_segments,
        workers,
        initial_bytes,
        max_filesize,
        writer,
        progress,
        progress_cb,
        cancel,
        make_fetch,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_bounded_window<F>(
    total_segments: usize,
    workers: usize,
    initial_bytes: u64,
    max_filesize: Option<u64>,
    writer: &mut BufWriter<File>,
    progress: &Arc<ProgressState>,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
    mut make_fetch: F,
) -> Result<u64, DownloadError>
where
    F: FnMut(usize) -> SegmentFetchFuture,
{
    let sem = Arc::new(Semaphore::new(workers));
    let (tx, mut rx) = mpsc::channel::<(usize, Bytes)>(workers * 2);
    let mut join_set: JoinSet<Result<(), DownloadError>> = JoinSet::new();

    let max_in_flight = workers * 2;
    let mut next_spawn = 0_usize;
    let mut next_write = 0_usize;
    let mut reorder_buf: BTreeMap<usize, Bytes> = BTreeMap::new();
    let mut total_written = 0_u64;

    let mut tx_opt = Some(tx);

    while next_spawn < total_segments && join_set.len() < max_in_flight {
        let idx = next_spawn;
        next_spawn += 1;
        let fut = make_fetch(idx);
        if let Some(sender) = &tx_opt {
            spawn_segment_task(&mut join_set, &sem, sender, idx, fut, cancel.clone());
        }
    }

    if next_spawn >= total_segments {
        tx_opt = None;
    }

    while next_write < total_segments {
        tokio::select! {
            () = cancel.cancelled() => {
                join_set.abort_all();
                return Err(DownloadError::Cancelled);
            }
            maybe_seg = rx.recv() => {
                if let Some((idx, data)) = maybe_seg {
                    progress.add_bytes(data.len() as u64, progress_cb);
                    progress.inc_fragment(progress_cb);
                    reorder_buf.insert(idx, data);

                    while let Some(buf) = reorder_buf.remove(&next_write) {
                        if let Some(limit) = max_filesize
                            && initial_bytes + total_written + buf.len() as u64 > limit
                        {
                            join_set.abort_all();
                            return Err(DownloadError::FileTooLarge {
                                limit,
                                actual: initial_bytes + total_written + buf.len() as u64,
                            });
                        }
                        writer.write_all(&buf)?;
                        total_written += buf.len() as u64;
                        next_write += 1;

                        if next_spawn < total_segments
                            && reorder_buf.len() + join_set.len() < max_in_flight
                            && let Some(sender) = &tx_opt
                        {
                            let spawn_idx = next_spawn;
                            next_spawn += 1;
                            let fut = make_fetch(spawn_idx);
                            spawn_segment_task(&mut join_set, &sem, sender, spawn_idx, fut, cancel.clone());
                            if next_spawn >= total_segments {
                                tx_opt = None;
                            }
                        }
                    }
                } else {
                    break;
                }
            }
            Some(res) = join_set.join_next(), if !join_set.is_empty() => {
                match res {
                    Ok(Ok(())) => {
                        if next_spawn < total_segments
                            && join_set.len() < max_in_flight
                            && let Some(sender) = &tx_opt
                        {
                            let spawn_idx = next_spawn;
                            next_spawn += 1;
                            let fut = make_fetch(spawn_idx);
                            spawn_segment_task(&mut join_set, &sem, sender, spawn_idx, fut, cancel.clone());
                            if next_spawn >= total_segments {
                                tx_opt = None;
                            }
                        }
                    }
                    Ok(Err(e)) => {
                        join_set.abort_all();
                        return Err(e);
                    }
                    Err(join_err) => {
                        join_set.abort_all();
                        return Err(DownloadError::Failed(format!("segment worker panicked: {join_err}")));
                    }
                }
            }
        }
    }

    // Drain any remaining tasks to surface errors cleanly
    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(join_err) => {
                return Err(DownloadError::Failed(format!(
                    "segment worker panicked: {join_err}"
                )));
            }
        }
    }

    writer.flush()?;
    Ok(total_written)
}

fn spawn_segment_task(
    join_set: &mut JoinSet<Result<(), DownloadError>>,
    sem: &Arc<Semaphore>,
    tx: &mpsc::Sender<(usize, Bytes)>,
    idx: usize,
    fut: SegmentFetchFuture,
    cancel: CancellationToken,
) {
    let sem = Arc::clone(sem);
    let tx = tx.clone();
    join_set.spawn(async move {
        let _permit = sem
            .acquire_owned()
            .await
            .map_err(|_| DownloadError::Cancelled)?;
        if cancel.is_cancelled() {
            return Err(DownloadError::Cancelled);
        }
        let data = fut.await?;
        tx.send((idx, data))
            .await
            .map_err(|_| DownloadError::Cancelled)?;
        Ok(())
    });
}
