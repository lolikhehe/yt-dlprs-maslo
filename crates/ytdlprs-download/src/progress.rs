use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Debug, Clone)]
pub enum ProgressEvent {
    Started {
        label: String,
        total_bytes: Option<u64>,
        total_fragments: Option<usize>,
    },
    Progress {
        label: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        fragments_done: u64,
        fragments_total: Option<usize>,
        speed_bps: f64,
    },
    FragmentCompleted {
        label: String,
        index: usize,
        total: usize,
    },
    Merging {
        label: String,
    },
    Finished {
        label: String,
        total_bytes: u64,
        elapsed_secs: f64,
    },
}

pub type ProgressCallback = Arc<dyn Fn(ProgressEvent) + Send + Sync>;

#[derive(Debug)]
pub struct ProgressState {
    label: String,
    downloaded_bytes: AtomicU64,
    total_bytes: AtomicU64, // 0 means unknown unless has_total is set, stored cleanly via helper
    has_total: bool,
    fragments_done: AtomicU64,
    fragments_total: Option<usize>,
    last_emit_ms: AtomicU64,
    start: Instant,
}

impl ProgressState {
    #[must_use]
    pub fn new(
        label: impl Into<String>,
        total_bytes: Option<u64>,
        fragments_total: Option<usize>,
    ) -> Self {
        Self {
            label: label.into(),
            downloaded_bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(total_bytes.unwrap_or(0)),
            has_total: total_bytes.is_some(),
            fragments_done: AtomicU64::new(0),
            fragments_total,
            last_emit_ms: AtomicU64::new(0),
            start: Instant::now(),
        }
    }

    pub fn add_bytes(&self, delta: u64, cb: Option<&ProgressCallback>) {
        let total_dl = self.downloaded_bytes.fetch_add(delta, Ordering::Relaxed) + delta;
        if let Some(cb) = cb {
            let elapsed = self.start.elapsed();
            let now_ms = elapsed.as_millis() as u64;
            let is_complete =
                self.has_total && total_dl >= self.total_bytes.load(Ordering::Relaxed);
            if is_complete {
                self.last_emit_ms.store(now_ms.max(1), Ordering::Relaxed);
            } else {
                let prev = self.last_emit_ms.load(Ordering::Relaxed);
                if prev != 0 && now_ms.saturating_sub(prev) < 50 {
                    return;
                }
                if self
                    .last_emit_ms
                    .compare_exchange(prev, now_ms.max(1), Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
                {
                    return;
                }
            }
            let elapsed_secs = elapsed.as_secs_f64().max(0.001);
            cb(ProgressEvent::Progress {
                label: self.label.clone(),
                downloaded_bytes: total_dl,
                total_bytes: self.total_bytes_opt(),
                fragments_done: self.fragments_done.load(Ordering::Relaxed),
                fragments_total: self.fragments_total,
                speed_bps: total_dl as f64 / elapsed_secs,
            });
        }
    }

    pub fn set_downloaded(&self, bytes: u64) {
        self.downloaded_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn record_fragment(&self, delta_bytes: u64, cb: Option<&ProgressCallback>) {
        let total_dl = self
            .downloaded_bytes
            .fetch_add(delta_bytes, Ordering::Relaxed)
            + delta_bytes;
        let done = self.fragments_done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(cb) = cb {
            if let Some(total) = self.fragments_total {
                cb(ProgressEvent::FragmentCompleted {
                    label: self.label.clone(),
                    index: done as usize,
                    total,
                });
            }
            let elapsed = self.start.elapsed();
            let now_ms = elapsed.as_millis() as u64;
            self.last_emit_ms.store(now_ms.max(1), Ordering::Relaxed);
            let elapsed_secs = elapsed.as_secs_f64().max(0.001);
            cb(ProgressEvent::Progress {
                label: self.label.clone(),
                downloaded_bytes: total_dl,
                total_bytes: self.total_bytes_opt(),
                fragments_done: done,
                fragments_total: self.fragments_total,
                speed_bps: total_dl as f64 / elapsed_secs,
            });
        }
    }

    pub fn inc_fragment(&self, cb: Option<&ProgressCallback>) {
        let done = self.fragments_done.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(cb) = cb {
            if let Some(total) = self.fragments_total {
                cb(ProgressEvent::FragmentCompleted {
                    label: self.label.clone(),
                    index: done as usize,
                    total,
                });
            }
            let total_dl = self.downloaded_bytes.load(Ordering::Relaxed);
            let elapsed = self.start.elapsed().as_secs_f64().max(0.001);
            cb(ProgressEvent::Progress {
                label: self.label.clone(),
                downloaded_bytes: total_dl,
                total_bytes: self.total_bytes_opt(),
                fragments_done: done,
                fragments_total: self.fragments_total,
                speed_bps: total_dl as f64 / elapsed,
            });
        }
    }

    #[must_use]
    pub fn downloaded_bytes(&self) -> u64 {
        self.downloaded_bytes.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn total_bytes_opt(&self) -> Option<u64> {
        if self.has_total {
            Some(self.total_bytes.load(Ordering::Relaxed))
        } else {
            None
        }
    }

    pub fn emit_started(&self, cb: Option<&ProgressCallback>) {
        if let Some(cb) = cb {
            cb(ProgressEvent::Started {
                label: self.label.clone(),
                total_bytes: self.total_bytes_opt(),
                total_fragments: self.fragments_total,
            });
        }
    }

    pub fn emit_finished(&self, cb: Option<&ProgressCallback>) {
        if let Some(cb) = cb {
            cb(ProgressEvent::Finished {
                label: self.label.clone(),
                total_bytes: self.downloaded_bytes(),
                elapsed_secs: self.start.elapsed().as_secs_f64(),
            });
        }
    }
}
