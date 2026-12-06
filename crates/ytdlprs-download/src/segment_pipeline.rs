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
    file: File,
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
        file,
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
    file: File,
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

    // Offload blocking buffered disk writes to a dedicated blocking task.
    let (write_tx, mut write_rx) = mpsc::channel::<Bytes>(4);
    let writer_handle = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        while let Some(buf) = write_rx.blocking_recv() {
            writer.write_all(&buf)?;
        }
        writer.flush()
    });

    let max_in_flight = workers * 2;
    let mut next_spawn = 0_usize;
    let mut next_write = 0_usize;
    let mut reorder_buf: BTreeMap<usize, Bytes> = BTreeMap::new();
    let mut total_written = 0_u64;
    let mut tx_opt = Some(tx);

    let refill = |next_spawn: &mut usize,
                  next_write: usize,
                  tx_opt: &mut Option<mpsc::Sender<(usize, Bytes)>>,
                  join_set: &mut JoinSet<Result<(), DownloadError>>,
                  make_fetch: &mut F| {
        while *next_spawn < total_segments && (*next_spawn - next_write) < max_in_flight {
            let Some(sender) = tx_opt.as_ref() else {
                break;
            };
            let idx = *next_spawn;
            *next_spawn += 1;
            let fut = make_fetch(idx);
            spawn_segment_task(join_set, &sem, sender, idx, fut, cancel.clone());
        }
        if *next_spawn >= total_segments {
            *tx_opt = None;
        }
    };

    refill(
        &mut next_spawn,
        next_write,
        &mut tx_opt,
        &mut join_set,
        &mut make_fetch,
    );

    let mut pipeline_err: Option<DownloadError> = None;

    while next_write < total_segments {
        tokio::select! {
            () = cancel.cancelled() => {
                join_set.abort_all();
                pipeline_err = Some(DownloadError::Cancelled);
                break;
            }
            maybe_seg = rx.recv() => {
                if let Some((idx, data)) = maybe_seg {
                    progress.record_fragment(data.len() as u64, progress_cb);
                    reorder_buf.insert(idx, data);

                    while let Some(buf) = reorder_buf.remove(&next_write) {
                        let buf_len = buf.len() as u64;
                        if let Some(limit) = max_filesize
                            && initial_bytes + total_written + buf_len > limit
                        {
                            join_set.abort_all();
                            pipeline_err = Some(DownloadError::FileTooLarge {
                                limit,
                                actual: initial_bytes + total_written + buf_len,
                            });
                            break;
                        }
                        if write_tx.send(buf).await.is_err() {
                            join_set.abort_all();
                            pipeline_err = Some(DownloadError::Failed(
                                "segment writer closed unexpectedly".into(),
                            ));
                            break;
                        }
                        total_written += buf_len;
                        next_write += 1;
                    }
                    if pipeline_err.is_some() {
                        break;
                    }
                    refill(
                        &mut next_spawn,
                        next_write,
                        &mut tx_opt,
                        &mut join_set,
                        &mut make_fetch,
                    );
                } else {
                    break;
                }
            }
            Some(res) = join_set.join_next(), if !join_set.is_empty() => {
                match res {
                    Ok(Ok(())) => {
                        refill(
                            &mut next_spawn,
                            next_write,
                            &mut tx_opt,
                            &mut join_set,
                            &mut make_fetch,
                        );
                    }
                    Ok(Err(e)) => {
                        join_set.abort_all();
                        pipeline_err = Some(e);
                        break;
                    }
                    Err(join_err) => {
                        join_set.abort_all();
                        pipeline_err = Some(DownloadError::Failed(format!(
                            "segment worker panicked: {join_err}"
                        )));
                        break;
                    }
                }
            }
        }
    }

    // Ensure writer task finishes and drops the File handle before returning (critical on Windows).
    drop(write_tx);
    let writer_res = writer_handle.await;

    if let Some(err) = pipeline_err {
        return Err(err);
    }

    match writer_res {
        Ok(Ok(())) => {}
        Ok(Err(io_err)) => return Err(DownloadError::Io(io_err)),
        Err(join_err) => {
            return Err(DownloadError::Failed(format!(
                "segment writer task panicked: {join_err}"
            )));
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
