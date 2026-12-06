use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct RateLimiter {
    inner: Arc<Mutex<Bucket>>,
}

#[derive(Debug)]
struct Bucket {
    rate_bytes_per_sec: f64,
    capacity: f64,
    tokens: f64,
    last_refill: Instant,
}

impl RateLimiter {
    #[must_use]
    pub fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        // Allow up to 1 second of burst (minimum 64 KiB for smooth small reads)
        let capacity = rate.max(65_536.0);
        Self {
            inner: Arc::new(Mutex::new(Bucket {
                rate_bytes_per_sec: rate,
                capacity,
                tokens: capacity,
                last_refill: Instant::now(),
            })),
        }
    }

    pub async fn acquire(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let wait_duration = {
            let mut guard = self.inner.lock().expect("rate limiter mutex poisoned");
            let now = Instant::now();
            let elapsed = now.duration_since(guard.last_refill).as_secs_f64();
            if elapsed > 0.0 {
                guard.tokens =
                    (guard.tokens + elapsed * guard.rate_bytes_per_sec).min(guard.capacity);
                guard.last_refill = now;
            }
            guard.tokens -= bytes as f64;
            if guard.tokens < 0.0 {
                let deficit = -guard.tokens;
                Duration::from_secs_f64(deficit / guard.rate_bytes_per_sec)
            } else {
                Duration::ZERO
            }
        };

        if !wait_duration.is_zero() {
            tokio::time::sleep(wait_duration).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rate_limiter_throttles_when_burst_exhausted() {
        let limiter = RateLimiter::new(500_000); // 500 KB/s, burst 500 KB
        // Drain initial 500 KB burst + 100 KB extra -> should sleep ~200ms
        let start = Instant::now();
        limiter.acquire(600_000).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(120),
            "elapsed was {elapsed:?}"
        );
    }
}
