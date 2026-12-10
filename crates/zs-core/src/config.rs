//! Runtime configuration with the defaults from the plan.

use crate::{Error, Result};
use std::time::Duration;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

#[derive(Clone, Debug)]
pub struct Config {
    pub connections: usize,
    pub block_size: u64,
    pub window_bytes: u64,
    pub retries: u32,
    pub request_timeout: Duration,
    pub stall_timeout: Duration,
    pub max_entry_uncompressed: u64,
    pub max_total_uncompressed: u64,
    /// Uncompressed / compressed, per entry.
    pub max_ratio: u64,
    pub max_entries: u64,
    /// Target size of one batched range request covering many small entries.
    pub batch_target: u64,
    /// Maximum number of extraction units (batches or large entries) in flight.
    pub unit_concurrency: usize,
    /// Threads decoding independent xz blocks / zstd frames in parallel.
    pub decode_threads: usize,
    /// Treat `connections` as a maximum and let the AIMD controller pick the active count
    /// (Mode B reader only).
    pub adaptive_connections: bool,
    /// Zip entries at least this big (compressed) can be continued part-way after a restart.
    pub checkpoint_min: u64,
    /// How much output between two saved positions of such an entry.
    pub checkpoint_every: u64,
    /// Disk space, beyond the extracted files themselves, that may hold data kept so that a
    /// zstd entry can continue after a restart (the whole compressed entry has to fit).
    /// Zero keeps nothing: such entries start again.
    pub extra_space: u64,
    /// Speed limit for downloads, in bytes per second, shared by all connections of the
    /// process. Zero: no limit.
    pub max_rate: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connections: 8,
            block_size: 4 * MIB,
            window_bytes: 128 * MIB,
            retries: 5,
            request_timeout: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(10),
            // Large single files are normal (disk images, game data); the total limit, the
            // ratio check and the free-space check still bound a hostile archive.
            max_entry_uncompressed: 1024 * GIB,
            max_total_uncompressed: 1024 * GIB,
            max_ratio: 2000,
            max_entries: 5_000_000,
            batch_target: 8 * MIB,
            unit_concurrency: 8,
            decode_threads: std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(4),
            adaptive_connections: false,
            checkpoint_min: 16 * MIB,
            checkpoint_every: 16 * MIB,
            extra_space: 2 * GIB,
            max_rate: 0,
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        let bad = |msg: &str| Err(Error::Unsupported(format!("invalid config: {msg}")));
        if self.connections == 0 {
            return bad("connections must be at least 1");
        }
        if self.connections > 256 {
            return bad("connections must be at most 256");
        }
        if self.block_size < 64 * KIB {
            return bad("block_size must be at least 64 KiB");
        }
        if self.window_bytes < self.block_size.saturating_mul(2) {
            return bad("window_bytes must be at least 2 * block_size");
        }
        if self.batch_target == 0 {
            return bad("batch_target must be non-zero");
        }
        if self.unit_concurrency == 0 {
            return bad("unit_concurrency must be at least 1");
        }
        if self.decode_threads == 0 {
            return bad("decode_threads must be at least 1");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid() {
        Config::default().validate().unwrap();
    }

    #[test]
    fn defaults_match_plan() {
        let c = Config::default();
        assert_eq!(c.connections, 8);
        assert_eq!(c.block_size, 4 * MIB);
        assert_eq!(c.window_bytes, 128 * MIB);
        assert_eq!(c.retries, 5);
        assert_eq!(c.max_ratio, 2000);
        assert_eq!(c.max_entries, 5_000_000);
    }

    #[test]
    fn zero_connections_rejected() {
        let c = Config {
            connections: 0,
            ..Config::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn too_many_connections_rejected() {
        let c = Config {
            connections: 257,
            ..Config::default()
        };
        assert!(c.validate().is_err());
        let ok = Config {
            connections: 256,
            ..Config::default()
        };
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn small_block_rejected() {
        let c = Config {
            block_size: 64 * KIB - 1,
            ..Config::default()
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn small_window_rejected() {
        let c = Config {
            block_size: MIB,
            window_bytes: 2 * MIB - 1,
            ..Config::default()
        };
        assert!(c.validate().is_err());
        let ok = Config {
            block_size: MIB,
            window_bytes: 2 * MIB,
            ..Config::default()
        };
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn batch_defaults_and_validation() {
        let c = Config::default();
        assert_eq!(c.batch_target, 8 * MIB);
        assert_eq!(c.unit_concurrency, 8);
        let z = Config {
            batch_target: 0,
            ..Config::default()
        };
        assert!(z.validate().is_err());
        let u = Config {
            unit_concurrency: 0,
            ..Config::default()
        };
        assert!(u.validate().is_err());
        let d = Config {
            decode_threads: 0,
            ..Config::default()
        };
        assert!(d.validate().is_err());
        assert!((1..=4).contains(&Config::default().decode_threads));
    }
}
