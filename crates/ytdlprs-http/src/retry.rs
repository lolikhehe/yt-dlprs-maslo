use std::future::Future;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::error::HttpError;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 10,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(15),
        }
    }
}

impl RetryPolicy {
    #[must_use]
    pub fn delay_for_attempt(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let exp = self
            .base_delay
            .saturating_mul(1_u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX));
        let capped = exp.min(self.max_delay);

        // Deterministic-free small jitter (+/- 20%) using subsec nanos
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let jitter_pct = f64::from(nanos % 40) / 100.0 + 0.8; // [0.80, 1.19]
        let jittered = Duration::from_secs_f64((capped.as_secs_f64() * jitter_pct).max(0.01));

        match retry_after {
            Some(ra) if ra > jittered => ra.min(Duration::from_secs(60)),
            _ => jittered.min(self.max_delay),
        }
    }
}

pub async fn retry_async<T, F, Fut>(
    policy: &RetryPolicy,
    cancel: &CancellationToken,
    mut op: F,
) -> Result<T, HttpError>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, HttpError>>,
{
    let mut attempt = 0_u32;
    loop {
        if cancel.is_cancelled() {
            return Err(HttpError::Cancelled);
        }

        match op(attempt).await {
            Ok(val) => return Ok(val),
            Err(err) => {
                if !err.is_retryable() || attempt >= policy.max_retries {
                    return Err(err);
                }
                let delay = policy.delay_for_attempt(attempt, err.retry_after());
                tracing::debug!(
                    attempt = attempt + 1,
                    max_retries = policy.max_retries,
                    ?delay,
                    error = %err,
                    "retrying HTTP operation"
                );
                tokio::select! {
                    () = cancel.cancelled() => return Err(HttpError::Cancelled),
                    () = tokio::time::sleep(delay) => {}
                }
                attempt += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn retries_transient_status_and_succeeds() {
        let policy = RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
        };
        let cancel = CancellationToken::new();
        let calls = AtomicU32::new(0);

        let res = retry_async(&policy, &cancel, |_| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 2 {
                    Err(HttpError::Status {
                        status: 503,
                        url: "http://example.com".into(),
                        retry_after: None,
                    })
                } else {
                    Ok("ok")
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(res, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn does_not_retry_404() {
        let policy = RetryPolicy {
            max_retries: 5,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(20),
        };
        let cancel = CancellationToken::new();
        let calls = AtomicU32::new(0);

        let err = retry_async(&policy, &cancel, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async {
                Err::<(), _>(HttpError::Status {
                    status: 404,
                    url: "http://example.com".into(),
                    retry_after: None,
                })
            }
        })
        .await
        .unwrap_err();

        assert!(!err.is_retryable());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
