//! Planning of extraction units: many small entries are batched into one range request,
//! large entries get their own multi-connection reader. Pure functions plus the synchronous
//! decoder for one unit.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use zs_core::{ByteRange, Config, Error, Password, ProgressEvent, ProgressSink, Result};
use zs_sink::{DestRoot, Journal, JournalEntry, OpenMode, RelPath};

use crate::continuing::{self, Start};
use crate::decode::{io_to_error, run_entry};
use crate::plan::ZipEntryPlan;

/// Largest run of skipped bytes (symlink data, directory records) we read through inside a
/// batch instead of starting a new request.
pub const MAX_GAP: u64 = 1024 * 1024;

/// One contiguous range request and the entries decoded, in order, from it.
#[derive(Debug, Clone)]
pub struct Unit {
    pub range: ByteRange,
    pub entries: Vec<(ZipEntryPlan, RelPath)>,
}

/// Groups `work` (offset order) into units. An entry whose span is at least `batch_target`
/// is a unit of its own; smaller entries are packed until a batch would exceed the target or
/// a gap larger than `MAX_GAP` separates two entries.
pub fn make_units(work: Vec<(ZipEntryPlan, RelPath)>, batch_target: u64) -> Vec<Unit> {
    let mut units: Vec<Unit> = Vec::new();
    let mut cur: Option<Unit> = None;
    for (e, rel) in work {
        let span = e.span;
        if span.len() >= batch_target {
            units.extend(cur.take());
            units.push(Unit {
                range: span,
                entries: vec![(e, rel)],
            });
            continue;
        }
        match cur.as_mut() {
            Some(u)
                if span.start >= u.range.end
                    && span.start - u.range.end <= MAX_GAP
                    && span.end - u.range.start <= batch_target =>
            {
                u.range.end = span.end;
                u.entries.push((e, rel));
            }
            _ => {
                units.extend(cur.take());
                cur = Some(Unit {
                    range: span,
                    entries: vec![(e, rel)],
                });
            }
        }
    }
    units.extend(cur);
    units
}

/// How many units run at once and how many blocks each reader may buffer, so that
/// `concurrency * window_blocks * block_size <= window_bytes` (given the config validates).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPlan {
    pub concurrency: usize,
    pub window_blocks: usize,
}

pub fn memory_plan(cfg: &Config, units: usize) -> MemoryPlan {
    let total_blocks = (cfg.window_bytes / cfg.block_size.max(1)).max(2) as usize;
    let concurrency = cfg
        .unit_concurrency
        .min(units.max(1))
        .min(total_blocks / 2)
        .max(1);
    MemoryPlan {
        concurrency,
        window_blocks: (total_blocks / concurrency).max(2),
    }
}

/// Upper bound of block memory held by in-flight readers.
pub fn peak_unit_buffered_bytes(cfg: &Config, units: usize) -> u64 {
    let p = memory_plan(cfg, units);
    p.concurrency as u64 * p.window_blocks as u64 * cfg.block_size
}

/// Reports the bytes read from the archive as they arrive, so progress (and the speed and ETA
/// computed from it) follows a large entry while it downloads instead of jumping when it ends.
pub struct CountedRead<R> {
    inner: R,
    sink: Arc<dyn ProgressSink>,
    counted: Arc<AtomicU64>,
    pending: u64,
}

/// Bytes accumulated before an event is sent; keeps the event rate low at high speeds.
const REPORT_EVERY: u64 = 256 * 1024;

impl<R> CountedRead<R> {
    pub fn new(inner: R, sink: Arc<dyn ProgressSink>, counted: Arc<AtomicU64>) -> Self {
        CountedRead {
            inner,
            sink,
            counted,
            pending: 0,
        }
    }

    fn flush(&mut self) {
        if self.pending > 0 {
            self.counted.fetch_add(self.pending, Ordering::Relaxed);
            self.sink
                .on_event(ProgressEvent::BytesFetched(self.pending));
            self.pending = 0;
        }
    }
}

impl<R: Read> Read for CountedRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pending += n as u64;
        if self.pending >= REPORT_EVERY {
            self.flush();
        }
        Ok(n)
    }
}

impl<R> Drop for CountedRead<R> {
    fn drop(&mut self) {
        self.flush();
    }
}

fn skip<R: Read>(stream: &mut R, n: u64) -> Result<()> {
    let copied = io::copy(&mut stream.by_ref().take(n), &mut io::sink()).map_err(io_to_error)?;
    if copied != n {
        return Err(Error::Corrupt("unexpected end of archive data".into()));
    }
    Ok(())
}

/// Everything `run_unit` needs besides the stream and the unit.
pub struct UnitCtx<'a> {
    pub root: &'a DestRoot,
    pub progress: &'a dyn ProgressSink,
    /// `Truncate` when resuming over files of an earlier run, `CreateNew` otherwise.
    pub mode: OpenMode,
    pub journal: Option<&'a Journal>,
    /// Entries decoded so that they can be continued later (by index), and the checked
    /// positions of those an earlier run left unfinished.
    pub(crate) continuable: &'a HashSet<usize>,
    pub(crate) starts: &'a HashMap<usize, Start>,
    pub(crate) checkpoint_every: u64,
    /// Disk space for the compressed data kept for zstd entries.
    pub(crate) cache: &'a continuing::CachePool,
    /// For protected entries.
    pub password: Option<&'a Password>,
    /// Test hook: `(finished counter, limit)`. Once `limit` entries finished, stop with
    /// `Cancelled`. Always `None` unless the `test-hooks` feature is on.
    pub abort_after: Option<(&'a AtomicU64, u64)>,
}

/// Decodes every entry of `unit` from `stream`, which starts at `unit.range.start`. A
/// continued entry is a unit of its own, starting where its remaining data does.
/// Returns (files, bytes written). A failing entry removes its own partial file; entries
/// finished before it stay (and are in the journal, which is only written after `finish`).
pub fn run_unit<R: Read>(mut stream: R, unit: &Unit, ctx: &UnitCtx<'_>) -> Result<(u64, u64)> {
    let mut pos = unit.range.start;
    let (mut files, mut bytes) = (0u64, 0u64);
    for (e, rel) in &unit.entries {
        let start = ctx.starts.get(&e.index);
        if start.is_none() {
            if e.span.start < pos {
                return Err(Error::Corrupt(format!("{}: overlapping entries", e.name)));
            }
            skip(&mut stream, e.span.start - pos)?;
        }
        ctx.progress.on_event(ProgressEvent::EntryStarted {
            path: e.name.clone(),
        });
        let n = match ctx.journal {
            Some(journal) if ctx.continuable.contains(&e.index) => {
                let span = start.map_or(e.span, |s| continuing::rest_of(&s.saved, e));
                let part = (&mut stream).take(span.len());
                continuing::run(part, e, rel, start, ctx, journal)?
            }
            _ => {
                let writer = ctx
                    .root
                    .create_file(rel, Some(e.uncompressed_size), ctx.mode)?;
                run_entry((&mut stream).take(e.span.len()), e, writer, ctx.password)?
            }
        };
        if let Some(j) = ctx.journal {
            j.append(&JournalEntry {
                i: e.index,
                name: e.name.clone(),
                size: n,
                crc: e.crc32,
            })?;
        }
        ctx.progress.on_event(ProgressEvent::EntryDone {
            path: e.name.clone(),
            bytes: n,
        });
        pos = e.span.end;
        files += 1;
        bytes += n;
        if let Some((counter, limit)) = ctx.abort_after {
            if counter.fetch_add(1, Ordering::SeqCst) + 1 >= limit {
                return Err(Error::Cancelled);
            }
        }
    }
    Ok((files, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{EntryKind, Method};

    const MIB: u64 = 1024 * 1024;

    fn ent(name: &str, start: u64, end: u64) -> (ZipEntryPlan, RelPath) {
        let e = ZipEntryPlan {
            index: 0,
            name: name.to_string(),
            kind: EntryKind::File,
            method: Method::Stored,
            crc32: 0,
            compressed_size: end - start,
            uncompressed_size: end - start,
            local_offset: start,
            span: ByteRange::new(start, end),
            dos_time: (0, 0),
            unix_mode: None,
            flags: 0,
            encryption: crate::crypt::Encryption::None,
        };
        (e, zs_sink::sanitize_entry_path(name).unwrap())
    }

    fn names(u: &Unit) -> Vec<&str> {
        u.entries.iter().map(|(e, _)| e.name.as_str()).collect()
    }

    #[test]
    fn empty_work_gives_no_units() {
        assert!(make_units(vec![], 8 * MIB).is_empty());
    }

    #[test]
    fn small_entries_are_packed_up_to_the_target() {
        let work: Vec<_> = (0..10)
            .map(|i| ent(&format!("f{i}"), i * MIB, (i + 1) * MIB))
            .collect();
        let u = make_units(work, 4 * MIB);
        assert_eq!(u.len(), 3);
        assert_eq!(names(&u[0]), ["f0", "f1", "f2", "f3"]);
        assert_eq!(u[0].range, ByteRange::new(0, 4 * MIB));
        assert_eq!(names(&u[2]), ["f8", "f9"]);
        assert!(u.iter().all(|u| u.range.len() <= 4 * MIB));
    }

    #[test]
    fn large_entry_is_its_own_unit_and_splits_neighbours() {
        let work = vec![
            ent("a", 0, 1000),
            ent("big", 1000, 1000 + 20 * MIB),
            ent("b", 1000 + 20 * MIB, 2000 + 20 * MIB),
        ];
        let u = make_units(work, 8 * MIB);
        assert_eq!(u.len(), 3);
        assert_eq!(names(&u[1]), ["big"]);
        assert_eq!(u[1].range, ByteRange::new(1000, 1000 + 20 * MIB));
    }

    #[test]
    fn small_gaps_are_read_through_big_gaps_split() {
        let work = vec![
            ent("a", 0, 100),
            ent("b", 100 + MAX_GAP, 200 + MAX_GAP),
            ent("c", 200 + 3 * MAX_GAP, 300 + 3 * MAX_GAP),
        ];
        let u = make_units(work, 8 * MIB);
        assert_eq!(u.len(), 2);
        assert_eq!(names(&u[0]), ["a", "b"]);
        assert_eq!(names(&u[1]), ["c"]);
    }

    #[test]
    fn every_entry_appears_exactly_once_in_order() {
        let mut work = Vec::new();
        let mut pos = 0;
        for i in 0..500u64 {
            let len = 1 + (i * 7919) % (3 * MIB);
            work.push(ent(&format!("f{i}"), pos, pos + len));
            pos += len + (i % 3) * 1000;
        }
        let units = make_units(work, 8 * MIB);
        let all: Vec<String> = units
            .iter()
            .flat_map(|u| u.entries.iter().map(|(e, _)| e.name.clone()))
            .collect();
        let want: Vec<String> = (0..500).map(|i| format!("f{i}")).collect();
        assert_eq!(all, want);
        for u in &units {
            assert_eq!(u.range.start, u.entries[0].0.span.start);
            assert_eq!(u.range.end, u.entries.last().unwrap().0.span.end);
        }
    }

    #[test]
    fn memory_plan_respects_the_window() {
        let cfg = Config::default();
        for units in [0usize, 1, 2, 8, 1000] {
            let p = memory_plan(&cfg, units);
            assert!(p.concurrency >= 1 && p.window_blocks >= 2);
            assert!(
                peak_unit_buffered_bytes(&cfg, units) <= cfg.window_bytes,
                "units={units}"
            );
        }
        // A single unit may use the whole window.
        assert_eq!(memory_plan(&cfg, 1).concurrency, 1);
        assert_eq!(memory_plan(&cfg, 1).window_blocks, 32);
        // Many units share it.
        assert_eq!(memory_plan(&cfg, 1000).concurrency, 8);
        assert_eq!(memory_plan(&cfg, 1000).window_blocks, 4);
    }

    #[test]
    fn memory_plan_tiny_window() {
        let cfg = Config {
            block_size: MIB,
            window_bytes: 2 * MIB,
            ..Config::default()
        };
        let p = memory_plan(&cfg, 100);
        assert_eq!((p.concurrency, p.window_blocks), (1, 2));
        assert!(peak_unit_buffered_bytes(&cfg, 100) <= cfg.window_bytes);
    }
}
