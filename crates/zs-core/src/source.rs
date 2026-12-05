//! The `RangeSource` abstraction every reader builds on.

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

#[async_trait::async_trait]
pub trait RangeSource: Send + Sync {
    fn identity(&self) -> &SourceIdentity;
    /// Returns exactly `range.len()` bytes or an `Err`. Never a short read.
    async fn read_range(&self, range: ByteRange) -> Result<bytes::Bytes>;
    /// Last `n` bytes of the object (`n` is clamped to `total_len`).
    async fn read_suffix(&self, n: u64) -> Result<bytes::Bytes>;
    /// One sequential GET of the whole object. Used by the no-range fallback.
    async fn open_full_stream(&self) -> Result<ByteStream>;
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
}
