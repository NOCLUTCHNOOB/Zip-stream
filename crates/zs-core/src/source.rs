//! The `RangeSource` abstraction every reader builds on.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::{ByteRange, Result};

/// A stream of chunks from one sequential GET.
pub type ByteStream = futures::stream::BoxStream<'static, Result<bytes::Bytes>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceIdentity {
    pub total_len: u64,
    /// Strong ETags only; weak ones are stored as `None`.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub accepts_ranges: bool,
}

/// Live control of one range fetch, shared between the fetcher and the scheduler.
///
/// `received` counts body bytes of the current attempt; the source updates it per chunk.
/// Once `received >= limit` the source stops reading (dropping the body, which closes the
/// request) and returns the bytes it has: at least `limit`, never more than the range.
#[derive(Debug)]
pub struct RangeCtl {
    pub received: AtomicU64,
    pub limit: AtomicU64,
}

impl Default for RangeCtl {
    fn default() -> Self {
        Self {
            received: AtomicU64::new(0),
            limit: AtomicU64::new(u64::MAX),
        }
    }
}

impl RangeCtl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::SeqCst)
    }

    pub fn limit(&self) -> u64 {
        self.limit.load(Ordering::SeqCst)
    }

    /// True when the fetcher should stop reading.
    pub fn reached(&self) -> bool {
        self.received() >= self.limit()
    }
}

#[async_trait::async_trait]
pub trait RangeSource: Send + Sync {
    fn identity(&self) -> &SourceIdentity;
    /// Returns exactly `range.len()` bytes or an `Err`. Never a short read.
    async fn read_range(&self, range: ByteRange) -> Result<bytes::Bytes>;
    /// Last `n` bytes of the object (`n` is clamped to `total_len`).
    async fn read_suffix(&self, n: u64) -> Result<bytes::Bytes>;
    /// One sequential GET of the whole object. Used by the no-range fallback.
    async fn open_full_stream(&self) -> Result<ByteStream>;
    /// Like `read_range`, but the caller may lower `ctl.limit` while the fetch runs to cut it
    /// short (see `RangeCtl`). The default ignores `ctl` and reads the whole range.
    async fn read_range_ctl(&self, range: ByteRange, ctl: Arc<RangeCtl>) -> Result<bytes::Bytes> {
        let b = self.read_range(range).await?;
        ctl.received.store(b.len() as u64, Ordering::SeqCst);
        Ok(b)
    }
    /// Cumulative number of throttling signals (429/503 answers and timeouts) seen so far,
    /// including ones that were retried. Feeds the adaptive connection controller.
    fn throttle_events(&self) -> u64 {
        0
    }
    /// Cumulative body bytes received so far, counted per chunk (0 if the source does not
    /// track it). Gives the adaptive controller a smooth throughput signal.
    fn bytes_received(&self) -> u64 {
        0
    }
    /// True while requests are deliberately waiting (paused, or the link needs attention).
    /// Nothing measured meanwhile says anything about the connection.
    fn held(&self) -> bool {
        false
    }
}
