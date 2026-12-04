//! Running limits for data that is decoded without a plan: total size, per-entry size,
//! compression ratio against the compressed bytes consumed so far, free disk space.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, Result};
use zs_sink::available_space;

const RATIO_EXEMPT_BELOW: u64 = 1024 * 1024;
const SPACE_CHECK_EVERY: u64 = 256 * 1024 * 1024;
const MIN_FREE: u64 = 64 * 1024 * 1024;

pub struct Meter {
    max_entry: u64,
    max_total: u64,
    max_ratio: u64,
    compressed: Arc<AtomicU64>,
    cancel: CancellationToken,
    dest: PathBuf,
    check_space: bool,
    total: u64,
    since_space_check: u64,
}

impl Meter {
    pub fn new(
        cfg: &Config,
        compressed: Arc<AtomicU64>,
        cancel: CancellationToken,
        dest: PathBuf,
        check_space: bool,
    ) -> Self {
        Self {
            max_entry: cfg.max_entry_uncompressed,
            max_total: cfg.max_total_uncompressed,
            max_ratio: cfg.max_ratio,
            compressed,
            cancel,
            dest,
            check_space,
            total: 0,
            since_space_check: 0,
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Call for every chunk of decoded data, written or skipped. `entry_so_far` is the size of
    /// the current entry including this chunk.
    pub fn produced(&mut self, n: u64, entry_so_far: u64) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.total = self.total.saturating_add(n);
        if entry_so_far > self.max_entry {
            return Err(Error::LimitExceeded(format!(
                "entry exceeds the per-entry limit {}",
                self.max_entry
            )));
        }
        if self.total > self.max_total {
            return Err(Error::LimitExceeded(
                "total uncompressed size over the limit".into(),
            ));
        }
        let consumed = self.compressed.load(Ordering::Relaxed);
        if self.total >= RATIO_EXEMPT_BELOW && self.total / consumed.max(1) > self.max_ratio {
            return Err(Error::LimitExceeded(format!(
                "compression ratio over {}",
                self.max_ratio
            )));
        }
        self.since_space_check += n;
        if self.check_space && self.since_space_check >= SPACE_CHECK_EVERY {
            self.since_space_check = 0;
            if available_space(&self.dest)? < MIN_FREE {
                return Err(Error::LimitExceeded("disk nearly full".into()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(f: impl FnOnce(&mut Config), compressed: u64) -> (Meter, Arc<AtomicU64>) {
        let mut cfg = Config::default();
        f(&mut cfg);
        let c = Arc::new(AtomicU64::new(compressed));
        let m = Meter::new(
            &cfg,
            c.clone(),
            CancellationToken::new(),
            std::env::temp_dir(),
            false,
        );
        (m, c)
    }

    #[test]
    fn ratio_is_exempt_for_the_first_mebibyte_then_enforced() {
        let (mut m, _) = meter(|c| c.max_ratio = 100, 1000);
        assert!(m.produced((1 << 20) - 1, (1 << 20) - 1).is_ok());
        // 2 MiB from 1000 bytes is a ratio of about 2000.
        assert!(matches!(
            m.produced(1 << 20, 1 << 20),
            Err(Error::LimitExceeded(_))
        ));
    }

    #[test]
    fn honest_data_passes_and_more_input_relaxes_the_ratio() {
        let (mut m, c) = meter(|c| c.max_ratio = 10, 1);
        assert!(m.produced(900_000, 900_000).is_ok());
        c.store(1 << 20, Ordering::Relaxed);
        assert!(m.produced(5 << 20, 5 << 20).is_ok());
    }

    #[test]
    fn entry_and_total_limits() {
        let (mut m, _) = meter(|c| c.max_entry_uncompressed = 100, 1 << 30);
        assert!(m.produced(100, 100).is_ok());
        assert!(matches!(m.produced(1, 101), Err(Error::LimitExceeded(_))));
        let (mut m, _) = meter(|c| c.max_total_uncompressed = 100, 1 << 30);
        assert!(m.produced(60, 60).is_ok());
        assert!(matches!(m.produced(60, 60), Err(Error::LimitExceeded(_))));
    }

    #[test]
    fn cancellation_stops_the_meter() {
        let cfg = Config::default();
        let cancel = CancellationToken::new();
        let mut m = Meter::new(
            &cfg,
            Arc::new(AtomicU64::new(1)),
            cancel.clone(),
            std::env::temp_dir(),
            false,
        );
        assert!(m.produced(1, 1).is_ok());
        cancel.cancel();
        assert!(matches!(m.produced(1, 1), Err(Error::Cancelled)));
    }
}
