//! Retry with exponential backoff and full jitter.

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, Result};

#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub base: Duration,
    pub cap: Duration,
    /// Longest `Retry-After` we will honour.
    pub max_retry_after: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base: Duration::from_millis(200),
            cap: Duration::from_secs(5),
            max_retry_after: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// Full jitter: a random delay in `0..=min(cap, base * 2^attempt)`.
    fn backoff(&self, attempt: u32) -> Duration {
        let exp = self
            .base
            .saturating_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX));
        let ceiling = exp.min(self.cap);
        let ms = ceiling.as_millis() as u64;
        Duration::from_millis(if ms == 0 { 0 } else { fastrand::u64(0..=ms) })
    }
}

pub async fn retry<T, F, Fut>(cfg: &Config, cancel: &CancellationToken, op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    retry_with(cfg, &RetryPolicy::default(), cancel, &|| None, op).await
}

/// Runs `op`, retrying only errors for which `Error::is_retryable` holds, up to
/// `cfg.retries` times. If `hint()` returns a delay (from `Retry-After`) it is used
/// instead of the jittered backoff, capped at `policy.max_retry_after`.
pub async fn retry_with<T, F, Fut>(
    cfg: &Config,
    policy: &RetryPolicy,
    cancel: &CancellationToken,
    hint: &(dyn Fn() -> Option<Duration> + Sync),
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt: u32 = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) if e.is_retryable() && attempt < cfg.retries => {
                let delay = match hint() {
                    Some(d) => d.min(policy.max_retry_after),
                    None => policy.backoff(attempt),
                };
                tracing::debug!(attempt, ?delay, error = %e, "retrying");
                tokio::select! {
                    _ = cancel.cancelled() => return Err(Error::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    fn fast() -> RetryPolicy {
        RetryPolicy {
            base: Duration::from_millis(1),
            cap: Duration::from_millis(4),
            max_retry_after: Duration::from_millis(200),
        }
    }

    #[tokio::test]
    async fn succeeds_after_transient_failures() {
        let n = AtomicU32::new(0);
        let cfg = Config::default();
        let r = retry_with(
            &cfg,
            &fast(),
            &CancellationToken::new(),
            &|| None,
            || async {
                if n.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(Error::HttpStatus(503))
                } else {
                    Ok(7)
                }
            },
        )
        .await;
        assert_eq!(r.unwrap(), 7);
        assert_eq!(n.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn non_retryable_fails_immediately() {
        let n = AtomicU32::new(0);
        let r: Result<()> = retry_with(
            &Config::default(),
            &fast(),
            &CancellationToken::new(),
            &|| None,
            || async {
                n.fetch_add(1, Ordering::SeqCst);
                Err(Error::HttpStatus(404))
            },
        )
        .await;
        assert!(matches!(r, Err(Error::HttpStatus(404))));
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn budget_exhausted_returns_last_error() {
        let n = AtomicU32::new(0);
        let cfg = Config {
            retries: 3,
            ..Config::default()
        };
        let r: Result<()> = retry_with(
            &cfg,
            &fast(),
            &CancellationToken::new(),
            &|| None,
            || async {
                n.fetch_add(1, Ordering::SeqCst);
                Err(Error::Network("x".into()))
            },
        )
        .await;
        assert!(matches!(r, Err(Error::Network(_))));
        assert_eq!(n.load(Ordering::SeqCst), 4); // 1 try + 3 retries
    }

    #[tokio::test]
    async fn cancelled_before_start_and_during_wait() {
        let token = CancellationToken::new();
        token.cancel();
        let r: Result<()> = retry(&Config::default(), &token, || async { Ok(()) }).await;
        assert!(matches!(r, Err(Error::Cancelled)));

        let token = CancellationToken::new();
        let t2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            t2.cancel();
        });
        let slow = RetryPolicy {
            base: Duration::from_secs(10),
            cap: Duration::from_secs(10),
            ..fast()
        };
        let r: Result<()> = retry_with(
            &Config::default(),
            &slow,
            &token,
            &|| Some(Duration::from_secs(10)),
            || async { Err(Error::HttpStatus(503)) },
        )
        .await;
        assert!(matches!(r, Err(Error::Cancelled)));
    }

    #[tokio::test]
    async fn retry_after_hint_is_used_and_capped() {
        let n = AtomicU32::new(0);
        let t = Instant::now();
        let r = retry_with(
            &Config::default(),
            &fast(),
            &CancellationToken::new(),
            &|| Some(Duration::from_secs(3600)), // capped to 200 ms
            || async {
                if n.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(Error::HttpStatus(429))
                } else {
                    Ok(())
                }
            },
        )
        .await;
        assert!(r.is_ok());
        let e = t.elapsed();
        assert!(
            e >= Duration::from_millis(180) && e < Duration::from_secs(2),
            "{e:?}"
        );
    }

    #[test]
    fn backoff_is_bounded() {
        let p = RetryPolicy::default();
        for attempt in 0..40 {
            assert!(p.backoff(attempt) <= p.cap);
        }
    }
}
