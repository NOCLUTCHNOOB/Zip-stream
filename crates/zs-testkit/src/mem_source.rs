//! In-memory `RangeSource` for tests, with failure and delay hooks.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use zs_core::{ByteRange, ByteStream, Error, RangeSource, Result, SourceIdentity};

/// Called before every `read_range` with the range and the 0-based number of earlier calls
/// for the same `range.start`. Returns an extra delay to apply.
pub type DelayHook = Arc<dyn Fn(ByteRange, u32) -> Duration + Send + Sync>;

pub struct MemSource {
    data: Arc<Vec<u8>>,
    identity: SourceIdentity,
    fail_first: AtomicU32,
    delay: Option<DelayHook>,
    calls: AtomicU32,
    per_start: std::sync::Mutex<std::collections::HashMap<u64, u32>>,
}

impl MemSource {
    pub fn new(data: Vec<u8>) -> Self {
        let identity = SourceIdentity {
            total_len: data.len() as u64,
            etag: None,
            last_modified: None,
            accepts_ranges: true,
        };
        Self {
            data: Arc::new(data),
            identity,
            fail_first: AtomicU32::new(0),
            delay: None,
            calls: AtomicU32::new(0),
            per_start: Default::default(),
        }
    }

    /// The first `n` calls to `read_range` fail with a retryable network error.
    pub fn with_fail_first(self, n: u32) -> Self {
        self.fail_first.store(n, Ordering::SeqCst);
        self
    }

    pub fn with_delay_hook(mut self, hook: DelayHook) -> Self {
        self.delay = Some(hook);
        self
    }

    pub fn with_etag(mut self, etag: &str) -> Self {
        self.identity.etag = Some(etag.to_string());
        self
    }

    /// Number of `read_range` calls so far (including failed ones).
    pub fn calls(&self) -> u32 {
        self.calls.load(Ordering::SeqCst)
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

#[async_trait::async_trait]
impl RangeSource for MemSource {
    fn identity(&self) -> &SourceIdentity {
        &self.identity
    }

    async fn read_range(&self, range: ByteRange) -> Result<Bytes> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let prior = {
            let mut map = self.per_start.lock().unwrap_or_else(|e| e.into_inner());
            let slot = map.entry(range.start).or_insert(0);
            let prior = *slot;
            *slot += 1;
            prior
        };
        if let Some(hook) = &self.delay {
            let d = hook(range, prior);
            if !d.is_zero() {
                tokio::time::sleep(d).await;
            }
        }
        // Compare-and-swap loop: `fetch_update` is deprecated on newer toolchains.
        let injected = {
            let mut n = self.fail_first.load(Ordering::SeqCst);
            loop {
                if n == 0 {
                    break false;
                }
                match self.fail_first.compare_exchange_weak(
                    n,
                    n - 1,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break true,
                    Err(seen) => n = seen,
                }
            }
        };
        if injected {
            return Err(Error::Network("injected failure".into()));
        }
        if range.end > self.identity.total_len || range.start > range.end {
            return Err(Error::HttpStatus(416));
        }
        Ok(Bytes::copy_from_slice(
            &self.data[range.start as usize..range.end as usize],
        ))
    }

    async fn read_suffix(&self, n: u64) -> Result<Bytes> {
        let total = self.identity.total_len;
        let start = total.saturating_sub(n);
        Ok(Bytes::copy_from_slice(&self.data[start as usize..]))
    }

    async fn open_full_stream(&self) -> Result<ByteStream> {
        let data = self.data.clone();
        let chunks: Vec<Result<Bytes>> = data
            .chunks(16 * 1024)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn src() -> MemSource {
        MemSource::new((0..100u8).collect())
    }

    #[tokio::test]
    async fn reads_exact_range() {
        let b = src().read_range(ByteRange::new(10, 15)).await.unwrap();
        assert_eq!(&b[..], &[10, 11, 12, 13, 14]);
    }

    #[tokio::test]
    async fn out_of_bounds_is_416() {
        let e = src().read_range(ByteRange::new(90, 101)).await.unwrap_err();
        assert!(matches!(e, Error::HttpStatus(416)));
    }

    #[tokio::test]
    async fn suffix_is_clamped() {
        let s = src();
        assert_eq!(s.read_suffix(3).await.unwrap().len(), 3);
        assert_eq!(s.read_suffix(1000).await.unwrap().len(), 100);
    }

    #[tokio::test]
    async fn fail_first_then_succeed() {
        let s = src().with_fail_first(2);
        let r = ByteRange::new(0, 4);
        assert!(s.read_range(r).await.unwrap_err().is_retryable());
        assert!(s.read_range(r).await.is_err());
        assert!(s.read_range(r).await.is_ok());
        assert_eq!(s.calls(), 3);
    }

    #[tokio::test]
    async fn delay_hook_sees_per_start_call_index() {
        let s = src().with_delay_hook(Arc::new(|_, prior| {
            if prior == 0 {
                Duration::from_millis(60)
            } else {
                Duration::ZERO
            }
        }));
        let r = ByteRange::new(0, 4);
        let t = std::time::Instant::now();
        s.read_range(r).await.unwrap();
        assert!(t.elapsed() >= Duration::from_millis(50));
        let t = std::time::Instant::now();
        s.read_range(r).await.unwrap();
        assert!(t.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn full_stream_reassembles() {
        let s = MemSource::new(vec![7u8; 40_000]);
        let mut stream = s.open_full_stream().await.unwrap();
        let mut total = 0;
        while let Some(c) = stream.next().await {
            total += c.unwrap().len();
        }
        assert_eq!(total, 40_000);
    }
}
