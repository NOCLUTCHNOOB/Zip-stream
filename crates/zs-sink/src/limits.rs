//! Declared-size limits shared by every extractor.

use std::sync::atomic::{AtomicU64, Ordering};

use zs_core::{Config, Error, Result};

const RATIO_EXEMPT_BELOW: u64 = 1024 * 1024;

pub struct LimitTracker {
    max_entry: u64,
    max_total: u64,
    max_ratio: u64,
    total: AtomicU64,
}

impl LimitTracker {
    pub fn new(cfg: &Config) -> Self {
        Self {
            max_entry: cfg.max_entry_uncompressed,
            max_total: cfg.max_total_uncompressed,
            max_ratio: cfg.max_ratio,
            total: AtomicU64::new(0),
        }
    }

    /// Checks one entry's declared sizes and adds it to the running total. Entries under
    /// 1 MiB are exempt from the ratio check. (Writers separately refuse to write past the
    /// declared size, so a lying header cannot expand.)
    pub fn check_entry(&self, declared: u64, compressed: u64) -> Result<()> {
        if declared > self.max_entry {
            return Err(Error::LimitExceeded(format!(
                "entry declares {declared} bytes, over the per-entry limit {}",
                self.max_entry
            )));
        }
        if declared >= RATIO_EXEMPT_BELOW && declared / compressed.max(1) > self.max_ratio {
            return Err(Error::LimitExceeded(format!(
                "compression ratio over {}",
                self.max_ratio
            )));
        }
        let max_total = self.max_total;
        // Compare-and-swap loop (not `fetch_update`, which newer toolchains deprecate
        // in favour of `try_update`, a method our MSRV does not have).
        let mut current = self.total.load(Ordering::SeqCst);
        loop {
            let next = match current.checked_add(declared).filter(|n| *n <= max_total) {
                Some(n) => n,
                None => {
                    return Err(Error::LimitExceeded(
                        "total uncompressed size over the limit".into(),
                    ))
                }
            };
            match self.total.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(seen) => current = seen,
            }
        }
    }

    pub fn total_declared(&self) -> u64 {
        self.total.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker(f: impl FnOnce(&mut Config)) -> LimitTracker {
        let mut c = Config::default();
        f(&mut c);
        LimitTracker::new(&c)
    }

    #[test]
    fn per_entry_limit() {
        let t = tracker(|c| c.max_entry_uncompressed = 1000);
        assert!(t.check_entry(1000, 10).is_ok());
        assert!(matches!(
            t.check_entry(1001, 10),
            Err(Error::LimitExceeded(_))
        ));
    }

    #[test]
    fn ratio_limit_with_small_entry_exemption() {
        let t = tracker(|c| c.max_ratio = 100);
        assert!(t.check_entry(500_000, 1).is_ok(), "under 1 MiB is exempt");
        assert!(t.check_entry(2 * 1024 * 1024, 21_000).is_ok());
        assert!(matches!(
            t.check_entry(2 * 1024 * 1024, 19_000),
            Err(Error::LimitExceeded(_))
        ));
        assert!(matches!(
            t.check_entry(5 * 1024 * 1024, 0),
            Err(Error::LimitExceeded(_))
        ));
    }

    #[test]
    fn total_limit_accumulates_and_failed_entries_do_not_count() {
        let t = tracker(|c| c.max_total_uncompressed = 100);
        t.check_entry(60, 60).unwrap();
        assert!(matches!(
            t.check_entry(50, 50),
            Err(Error::LimitExceeded(_))
        ));
        assert_eq!(t.total_declared(), 60);
        t.check_entry(40, 40).unwrap();
        assert_eq!(t.total_declared(), 100);
    }

    #[test]
    fn overflow_is_a_limit_error_not_a_wrap() {
        let t = tracker(|c| {
            c.max_total_uncompressed = u64::MAX;
            c.max_entry_uncompressed = u64::MAX;
            c.max_ratio = u64::MAX;
        });
        t.check_entry(u64::MAX - 1, u64::MAX).unwrap();
        assert!(t.check_entry(5, 5).is_err());
    }
}
