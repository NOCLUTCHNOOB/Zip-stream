//! A speed limit shared by every connection that downloads in this process.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zs_core::{Error, Result};

/// Hands out time slots: a chunk of `n` bytes takes `n / rate` seconds of the shared line, and
/// whoever asks next waits until the line is free. Idle time is not saved up, so there are no
/// bursts beyond one chunk.
pub struct RateLimiter {
    bytes_per_sec: u64,
    free_at: Mutex<Instant>,
}

impl RateLimiter {
    /// `bytes_per_sec` must not be zero.
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            bytes_per_sec: bytes_per_sec.max(1),
            free_at: Mutex::new(Instant::now()),
        }
    }

    pub fn rate(&self) -> u64 {
        self.bytes_per_sec
    }

    /// Waits until `n` more bytes may be passed on. `Cancelled` if `cancel` fires first.
    pub async fn pace(&self, n: usize, cancel: &CancellationToken) -> Result<()> {
        let cost = Duration::from_secs_f64(n as f64 / self.bytes_per_sec as f64);
        let start = {
            let mut free_at = self.free_at.lock().unwrap_or_else(PoisonError::into_inner);
            let start = (*free_at).max(Instant::now());
            *free_at = start + cost;
            start
        };
        if start <= Instant::now() {
            return Ok(());
        }
        tokio::select! {
            _ = cancel.cancelled() => Err(Error::Cancelled),
            () = tokio::time::sleep_until(start) => Ok(()),
        }
    }
}

static SHARED: Mutex<Option<Arc<RateLimiter>>> = Mutex::new(None);

/// The limiter every source in this process uses for `bytes_per_sec`, so that the limit is
/// for the whole app and not per connection. `None` for zero (no limit). A different rate
/// replaces it for sources made afterwards.
pub fn shared(bytes_per_sec: u64) -> Option<Arc<RateLimiter>> {
    if bytes_per_sec == 0 {
        return None;
    }
    let mut slot = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    match slot.as_ref() {
        Some(l) if l.rate() == bytes_per_sec => Some(l.clone()),
        _ => {
            let l = Arc::new(RateLimiter::new(bytes_per_sec));
            *slot = Some(l.clone());
            Some(l)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chunks_are_spread_over_time() {
        let l = RateLimiter::new(1_000_000);
        let cancel = CancellationToken::new();
        let t = std::time::Instant::now();
        for _ in 0..5 {
            l.pace(100_000, &cancel).await.unwrap();
        }
        // 500 kB at 1 MB/s: the first chunk goes at once, the rest wait 0.1 s each.
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(350), "{took:?}");
        assert!(took < Duration::from_millis(900), "{took:?}");
    }

    #[tokio::test]
    async fn idle_time_is_not_saved_up() {
        let l = RateLimiter::new(1_000_000);
        let cancel = CancellationToken::new();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let t = std::time::Instant::now();
        for _ in 0..4 {
            l.pace(100_000, &cancel).await.unwrap();
        }
        assert!(t.elapsed() >= Duration::from_millis(250));
    }

    #[tokio::test]
    async fn waiting_can_be_cancelled() {
        let l = RateLimiter::new(1_000);
        let cancel = CancellationToken::new();
        l.pace(10_000, &cancel).await.unwrap();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.cancel();
        });
        let t = std::time::Instant::now();
        assert!(matches!(
            l.pace(10_000, &cancel).await,
            Err(Error::Cancelled)
        ));
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn zero_means_no_limit_and_one_limiter_is_shared() {
        assert!(shared(0).is_none());
        let a = shared(123_456).unwrap();
        let b = shared(123_456).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let c = shared(654_321).unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
    }
}
