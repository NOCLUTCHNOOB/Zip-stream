//! Mode A: entry-parallel extraction of a remote zip, straight to the final files.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Error, Password, ProgressEvent, ProgressSink, RangeSource,
    Result, SourceIdentity,
};
use zs_reader::{ConnectionGate, OrderedRangeReader, ReaderParams};
use zs_sink::{
    check_header, dos_to_system_time, ensure_space, sanitize_entry_path, DestRoot, Journal,
    LimitTracker, OpenMode, RelPath, SinkOptions, JOURNAL_DIR,
};

use crate::continuing::{self, Start};
use crate::plan::{EntryKind, Method, ZipEntryPlan, ZipPlan};
use crate::resume::{data_entries, header_for, plan_with_resume};
use crate::units::{make_units, memory_plan, run_unit, CountedRead, Unit, UnitCtx};

pub struct ExtractOptions {
    pub cfg: Config,
    pub dest: PathBuf,
    pub sink: SinkOptions,
    pub progress: Arc<dyn ProgressSink>,
    pub cancel: CancellationToken,
    /// `Some` turns on the resume journal in `<dest>/.zipstream`.
    pub journal: Option<JournalOptions>,
    /// Refuse to start when the remaining bytes do not fit on the disk.
    pub check_space: bool,
    /// For protected entries. Never written anywhere.
    pub password: Option<Password>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JournalOptions {
    /// Ignore (delete) an existing journal and re-extract everything, overwriting files.
    pub restart: bool,
    /// Replace files that are in the way, keeping what an earlier run finished.
    pub overwrite: bool,
    /// Re-hash files the journal lists as done before skipping them.
    pub verify: bool,
    /// `sync_all` after every journal line.
    pub durable: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtractReport {
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub bytes_written: u64,
    /// Range requests issued by the extraction (not counting planning).
    pub requests: u64,
    /// Files (already counted in `files`) found complete from an earlier run and not fetched.
    pub resumed_files: u64,
    pub resumed_bytes: u64,
}

pub(crate) struct Prepared {
    pub root: Arc<DestRoot>,
    /// Entries that still need their data fetched, in offset order.
    pub work: Vec<(ZipEntryPlan, RelPath)>,
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub resumed_files: u64,
    pub resumed_bytes: u64,
}

/// Everything that can be decided and done before downloading a single data byte: validate
/// every name, method and size (so a hostile archive writes nothing at all), create the
/// directories and empty files, and skip symlinks with a warning.
#[cfg(test)]
pub(crate) fn prepare(plan: &ZipPlan, opts: &ExtractOptions) -> Result<Prepared> {
    let rels = validate(plan, opts)?;
    let root = DestRoot::new(&opts.dest, opts.sink.clone())?;
    materialize(plan, rels, opts, root, None, OpenMode::CreateNew)
}

/// Pass 1: no filesystem access, whole-archive validation. Returns each entry's safe path.
pub(crate) fn validate(plan: &ZipPlan, opts: &ExtractOptions) -> Result<Vec<RelPath>> {
    let limits = LimitTracker::new(&opts.cfg);
    let mut seen = HashSet::new();
    let mut rels = Vec::with_capacity(plan.entries.len());
    for e in &plan.entries {
        let rel = sanitize_entry_path(&e.name)?;
        if rel
            .components()
            .first()
            .is_some_and(|c| c.eq_ignore_ascii_case(JOURNAL_DIR))
        {
            return Err(Error::UnsafePath(format!(
                "{} collides with the resume journal directory",
                e.name
            )));
        }
        if e.kind == EntryKind::File {
            if let Method::Other(m) = e.method {
                return Err(Error::Unsupported(format!("zip method {m} ({})", e.name)));
            }
            limits.check_entry(e.uncompressed_size, e.compressed_size)?;
            if opts.sink.detect_case_collisions && !seen.insert(rel.to_unix_string().to_lowercase())
            {
                return Err(Error::UnsafePath(format!(
                    "case collision or duplicate entry: {}",
                    rel.to_unix_string()
                )));
            }
        }
        rels.push(rel);
    }
    Ok(rels)
}

/// Pass 2: touch the filesystem. `remaining` (positions in `plan.entries`) limits the data
/// work when resuming; `None` means every data entry.
pub(crate) fn materialize(
    plan: &ZipPlan,
    rels: Vec<RelPath>,
    opts: &ExtractOptions,
    root: DestRoot,
    remaining: Option<&HashSet<usize>>,
    mode: OpenMode,
) -> Result<Prepared> {
    let root = Arc::new(root);
    let (mut files, mut dirs, mut skipped) = (0u64, 0u64, 0u64);
    let (mut resumed_files, mut resumed_bytes) = (0u64, 0u64);
    let mut work = Vec::new();
    for (pos, (e, rel)) in plan.entries.iter().zip(rels).enumerate() {
        match e.kind {
            EntryKind::Dir => {
                root.create_dir(&rel, e.unix_mode)?;
                dirs += 1;
            }
            EntryKind::Symlink => {
                skipped += 1;
                opts.progress.on_event(ProgressEvent::Warning(format!(
                    "skipped symlink {}",
                    e.name
                )));
            }
            EntryKind::File if e.uncompressed_size == 0 && e.compressed_size == 0 => {
                let w = root.create_file(&rel, Some(0), mode)?;
                let mtime = dos_to_system_time(e.dos_time.0, e.dos_time.1);
                w.finish(Some(e.crc32), mtime, e.unix_mode.filter(|m| m & 0o400 != 0))?;
                files += 1;
            }
            EntryKind::File if remaining.is_some_and(|r| !r.contains(&pos)) => {
                // Finished in an earlier run. Register the name for collision checks only.
                root.resolve_file(&rel)?;
                files += 1;
                resumed_files += 1;
                resumed_bytes += e.uncompressed_size;
            }
            EntryKind::File => work.push((e.clone(), rel)),
        }
    }
    Ok(Prepared {
        root,
        work,
        files,
        dirs,
        skipped,
        resumed_files,
        resumed_bytes,
    })
}

#[cfg(feature = "test-hooks")]
fn abort_limit() -> Option<u64> {
    std::env::var("ZIPSTREAM_TEST_ABORT_AFTER_ENTRIES")
        .ok()?
        .parse()
        .ok()
}
#[cfg(not(feature = "test-hooks"))]
fn abort_limit() -> Option<u64> {
    None
}

#[cfg(feature = "test-hooks")]
fn fake_free_space() -> Option<u64> {
    std::env::var("ZIPSTREAM_FAKE_FREE_SPACE")
        .ok()?
        .parse()
        .ok()
}
#[cfg(not(feature = "test-hooks"))]
fn fake_free_space() -> Option<u64> {
    None
}

/// Counts range requests made through it.
pub struct CountingSource {
    inner: Arc<dyn RangeSource>,
    requests: AtomicU64,
}

impl CountingSource {
    pub fn new(inner: Arc<dyn RangeSource>) -> Self {
        Self {
            inner,
            requests: AtomicU64::new(0),
        }
    }

    /// Range requests (including suffix reads) made so far.
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl RangeSource for CountingSource {
    fn held(&self) -> bool {
        self.inner.held()
    }

    fn identity(&self) -> &SourceIdentity {
        self.inner.identity()
    }
    async fn read_range(&self, range: ByteRange) -> Result<::bytes::Bytes> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.inner.read_range(range).await
    }
    async fn read_suffix(&self, n: u64) -> Result<::bytes::Bytes> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.inner.read_suffix(n).await
    }
    async fn read_range_ctl(
        &self,
        range: ByteRange,
        ctl: Arc<zs_core::RangeCtl>,
    ) -> Result<::bytes::Bytes> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.inner.read_range_ctl(range, ctl).await
    }
    async fn open_full_stream(&self) -> Result<ByteStream> {
        self.inner.open_full_stream().await
    }
    fn throttle_events(&self) -> u64 {
        self.inner.throttle_events()
    }
    fn bytes_received(&self) -> u64 {
        self.inner.bytes_received()
    }
}

fn join_error(e: tokio::task::JoinError) -> Error {
    Error::Io(std::io::Error::other(format!(
        "extraction task failed: {e}"
    )))
}

/// Extracts every entry of `plan`. Entries are grouped into units (small entries batched into
/// one range request, large entries alone); each unit is fetched by its own
/// `OrderedRangeReader` and decoded on a blocking thread straight into the final files. The first error cancels everything else and is returned.
pub async fn extract_zip(
    src: Arc<dyn RangeSource>,
    plan: ZipPlan,
    opts: ExtractOptions,
) -> Result<ExtractReport> {
    opts.cfg.validate()?;
    opts.progress.on_event(ProgressEvent::Planned {
        entries: plan.entries.len() as u64,
        compressed: plan.total_compressed,
        uncompressed: plan.total_uncompressed,
    });
    let rels = validate(&plan, &opts)?;
    crate::crypt::check_early(src.as_ref(), &plan, opts.password.as_ref()).await?;

    // Resume: decide what is already done before touching the destination.
    let jdir = opts.dest.join(JOURNAL_DIR);
    let header = header_for(&plan, src.identity());
    let mut done = Vec::new();
    let mut owned = HashSet::new();
    let mut restarting = false;
    let mut had_journal = false;
    if let Some(jo) = &opts.journal {
        if jo.restart {
            Journal::discard(&jdir)?;
            restarting = true;
        } else if let Some((old, entries, created)) = Journal::load(&jdir)? {
            check_header(&old, &header)?;
            done = entries;
            owned = created;
            had_journal = true;
        }
    }
    let mut saved = match &opts.journal {
        Some(_) if had_journal => Journal::checkpoints(&jdir)?,
        _ => HashMap::new(),
    };
    let verify = opts.journal.as_ref().is_some_and(|j| j.verify);
    let (remaining, bytes_remaining) = plan_with_resume(&plan, &opts.dest, &done, verify);
    let compressed = |i: usize| plan.entries[i].compressed_size;
    let earlier = data_entries(&plan).map(compressed).sum::<u64>()
        - remaining.iter().copied().map(compressed).sum::<u64>();
    let finished = data_entries(&plan).count() - remaining.len();
    if opts.check_space {
        // Files that are half written need only the rest.
        let kept: u64 = saved
            .values()
            .filter(|c| {
                plan.entries
                    .get(c.part)
                    .is_some_and(|e| continuing::plausible(c, e))
            })
            // (A kept zstd entry is decoded again from its compressed data.)
            .map(|c| if c.cache { 0 } else { c.len })
            .sum();
        // Zstd entries that will keep their compressed data need room for it as well.
        let extra = if opts.journal.is_some() {
            let limit = opts.cfg.extra_space;
            remaining
                .iter()
                .map(|&i| &plan.entries[i])
                .filter(|e| {
                    e.method == crate::plan::Method::Zstd
                        && e.compressed_size >= opts.cfg.checkpoint_min
                        && e.compressed_size <= limit
                })
                .map(|e| e.compressed_size)
                .sum::<u64>()
                .min(limit)
        } else {
            0
        };
        ensure_space(
            &opts.dest,
            bytes_remaining.saturating_sub(kept).saturating_add(extra),
            fake_free_space(),
        )?;
    }
    let journal: Option<Arc<Journal>> = match &opts.journal {
        None => None,
        Some(jo) if had_journal => Some(Arc::new(Journal::open_append(&jdir, jo.durable)?)),
        Some(jo) => Some(Arc::new(Journal::create(&jdir, &header, jo.durable)?)),
    };
    let remaining_set: std::collections::HashSet<usize> = remaining.iter().copied().collect();
    let all_data = data_entries(&plan).count();
    let mode = if restarting || opts.journal.as_ref().is_some_and(|j| j.overwrite) {
        OpenMode::Truncate
    } else if had_journal {
        OpenMode::Resume
    } else {
        OpenMode::CreateNew
    };
    let root = DestRoot::new(&opts.dest, opts.sink.clone())?.tracking(journal.as_ref(), owned);
    let prepared = materialize(
        &plan,
        rels,
        &opts,
        root,
        (remaining.len() != all_data).then_some(&remaining_set),
        mode,
    )?;
    let counting = Arc::new(CountingSource::new(src));
    let source: Arc<dyn RangeSource> = counting.clone();
    let gate = ConnectionGate::new(opts.cfg.connections);
    let child = opts.cancel.child_token();
    let handle = tokio::runtime::Handle::current();
    let mut report = ExtractReport {
        files: prepared.files,
        dirs: prepared.dirs,
        skipped: prepared.skipped,
        resumed_files: prepared.resumed_files,
        resumed_bytes: prepared.resumed_bytes,
        ..ExtractReport::default()
    };
    // Which entries save their position, and which continue from one.
    let taken: HashSet<String> = if journal.is_some() {
        // Directory entries end in a slash, and a file's directories may have no entry of
        // their own: a working name must not land on either.
        let mut names = HashSet::new();
        for e in &plan.entries {
            // The name as it will be written (`./a`, `a//b` and `a\b` are what the sanitiser
            // makes of them), because that is what a working name would collide with.
            let Ok(rel) = sanitize_entry_path(&e.name) else {
                continue;
            };
            let name = rel.to_unix_string().to_lowercase();
            let mut above = name.as_str();
            while let Some(i) = above.rfind('/') {
                above = &above[..i];
                names.insert(above.to_string());
            }
            names.insert(name);
        }
        names
    } else {
        HashSet::new()
    };
    let mut continuable = HashSet::new();
    let mut starts = HashMap::new();
    let mut fresh = Vec::new();
    let mut units = Vec::new();
    let mut part_done = 0u64;
    for (e, rel) in prepared.work {
        let old = saved
            .remove(&e.index)
            .filter(|c| continuing::plausible(c, &e));
        if journal.is_some()
            && (old.is_some()
                || continuing::can_continue(&e, &rel, opts.cfg.checkpoint_min, &taken))
        {
            continuable.insert(e.index);
        }
        let Some(old) = old else {
            fresh.push((e, rel));
            continue;
        };
        let window = {
            let root = prepared.root.clone();
            let rel = rel.clone();
            let (len, crc, consumed, cache) = (old.len, old.crc, old.consumed, old.cache);
            tokio::task::spawn_blocking(move || {
                if cache {
                    Ok(root.check_cache(&rel, consumed, crc)?.then(Vec::new))
                } else {
                    root.check_partial(&rel, len, crc, continuing::WINDOW)
                }
            })
            .await
            .map_err(join_error)??
        };
        match window {
            Some(window) => {
                let range = continuing::rest_of(&old, &e);
                part_done += range.start - e.span.start;
                starts.insert(e.index, Start { saved: old, window });
                units.push(Unit {
                    range,
                    entries: vec![(e, rel)],
                });
            }
            // Changed or gone since: this file starts again.
            None => fresh.push((e, rel)),
        }
    }
    units.extend(make_units(fresh, opts.cfg.batch_target));
    if finished > 0 || part_done > 0 {
        opts.progress.on_event(ProgressEvent::Resumed {
            entries: finished as u64,
            compressed: earlier + part_done,
        });
    }
    let continuable = Arc::new(continuable);
    let starts = Arc::new(starts);
    let every = opts.cfg.checkpoint_every;
    let cache = Arc::new(continuing::CachePool::new(opts.cfg.extra_space));
    let password = opts.password.clone();
    let mem = memory_plan(&opts.cfg, units.len());
    let abort = abort_limit().map(|n| (Arc::new(AtomicU64::new(0)), n));
    let mut first_err: Option<Error> = None;
    let mut set: JoinSet<Result<(u64, u64)>> = JoinSet::new();

    let record = |res: std::result::Result<Result<(u64, u64)>, tokio::task::JoinError>,
                  report: &mut ExtractReport,
                  first_err: &mut Option<Error>| {
        match res.map_err(join_error).and_then(|r| r) {
            Ok((files, bytes)) => {
                report.files += files;
                report.bytes_written += bytes;
            }
            Err(e) => {
                if first_err.is_none() {
                    *first_err = Some(e);
                }
            }
        }
    };

    for unit in units {
        // Keep at most `mem.concurrency` units in flight; reap one before starting the next.
        while first_err.is_none() && set.len() >= mem.concurrency {
            if let Some(res) = set.join_next().await {
                record(res, &mut report, &mut first_err);
            }
        }
        if first_err.is_some() {
            break;
        }
        if opts.cancel.is_cancelled() {
            first_err = Some(Error::Cancelled);
            break;
        }
        let blocks = unit.range.len().div_ceil(opts.cfg.block_size.max(1)) as usize;
        let params = ReaderParams {
            range: unit.range,
            block_size: opts.cfg.block_size,
            window_blocks: mem.window_blocks.min(blocks.max(2)),
            workers: opts.cfg.connections.min(blocks).max(1),
            hedge_after: Duration::from_secs(3),
            adaptive: None,
            steal: false,
        };
        let reader = OrderedRangeReader::spawn(source.clone(), params, gate.clone(), child.clone());
        let root = prepared.root.clone();
        let progress = opts.progress.clone();
        let handle = handle.clone();
        let journal = journal.clone();
        let abort = abort.clone();
        let continuable = continuable.clone();
        let starts = starts.clone();
        let cache = cache.clone();
        let password = password.clone();
        set.spawn(async move {
            let fetched = unit.range.len();
            let counted = Arc::new(AtomicU64::new(0));
            let counted_in = counted.clone();
            let out = tokio::task::spawn_blocking(move || {
                let ctx = UnitCtx {
                    root: &root,
                    progress: progress.as_ref(),
                    mode,
                    journal: journal.as_deref(),
                    continuable: &continuable,
                    starts: &starts,
                    checkpoint_every: every,
                    cache: &cache,
                    password: password.as_ref(),
                    abort_after: abort.as_ref().map(|(c, n)| (c.as_ref(), *n)),
                };
                // Bytes are reported as they are read, not when the whole unit ends.
                let stream = CountedRead::new(
                    reader.into_blocking_read(handle),
                    progress.clone(),
                    counted_in,
                );
                run_unit(stream, &unit, &ctx).map(|r| (r, progress))
            })
            .await
            .map_err(join_error)??;
            let ((files, bytes), progress) = out;
            // Whatever of the unit's range was never read (gaps, a trailing descriptor).
            let rest = fetched.saturating_sub(counted.load(Ordering::Relaxed));
            if rest > 0 {
                progress.on_event(ProgressEvent::BytesFetched(rest));
            }
            Ok((files, bytes))
        });
    }
    if first_err.is_some() {
        child.cancel();
    }
    while let Some(res) = set.join_next().await {
        record(res, &mut report, &mut first_err);
        if first_err.is_some() {
            // A failure after the dispatch loop ended must stop the units still running.
            child.cancel();
        }
    }
    report.requests = counting.requests();
    match first_err {
        Some(e) => {
            if let Some(j) = &journal {
                let _ = j.flush(); // keep what finished, so a rerun can skip it
            }
            Err(e)
        }
        None => {
            if let Some(j) = journal {
                match Arc::try_unwrap(j) {
                    Ok(j) => j.finish()?,
                    Err(_) => Journal::discard(&jdir)?,
                }
            }
            Ok(report)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::plan_zip;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;
    use zs_net::{probe_with, ClientOptions, HttpSource, ProbeOutcome};
    use zs_testkit::fixtures::{compressible, pseudo_random, zip_deflate, zip_mixed, zip_stored};
    use zs_testkit::{Behavior, MemSource, TestServer};

    #[derive(Default)]
    struct Collect(Mutex<Vec<ProgressEvent>>);
    impl ProgressSink for Collect {
        fn on_event(&self, ev: ProgressEvent) {
            self.0.lock().unwrap().push(ev);
        }
    }
    impl Collect {
        fn warnings(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    ProgressEvent::Warning(w) => Some(w.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    type Files = Vec<(&'static str, Vec<u8>)>;

    fn opts(dest: &Path, cfg: Config, progress: Arc<dyn ProgressSink>) -> ExtractOptions {
        ExtractOptions {
            cfg,
            dest: dest.to_path_buf(),
            sink: SinkOptions::default(),
            progress,
            cancel: CancellationToken::new(),
            journal: None,
            check_space: false,
            password: None,
        }
    }

    fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let name = format!("{prefix}{}", e.file_name().to_string_lossy());
                if e.file_type().unwrap().is_dir() {
                    out.insert(format!("{name}/"), Vec::new());
                    walk(&e.path(), &format!("{name}/"), out);
                } else {
                    out.insert(name, std::fs::read(e.path()).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, "", &mut out);
        out
    }

    fn expected(files: &[(&str, Vec<u8>)]) -> BTreeMap<String, Vec<u8>> {
        let mut m: BTreeMap<String, Vec<u8>> = files
            .iter()
            .map(|(n, d)| (n.to_string(), d.clone()))
            .collect();
        // Implied parent directories.
        for (n, _) in files {
            let mut p = String::new();
            let parts: Vec<&str> = n.split('/').collect();
            for part in &parts[..parts.len() - 1] {
                p.push_str(part);
                p.push('/');
                m.entry(p.clone()).or_default();
            }
        }
        m
    }

    async fn serve(zip: Vec<u8>, b: Behavior) -> (TestServer, Arc<HttpSource>) {
        let s = TestServer::start().await;
        s.add_file("/f.zip", zip, b);
        let url = reqwest::Url::parse(&s.url("/f.zip")).unwrap();
        let out = probe_with(
            &url,
            &Config::default(),
            ClientOptions {
                force_http1: false,
                no_proxy: true,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        match out {
            ProbeOutcome::Ranged { source, .. } => (s, Arc::new(source)),
            ProbeOutcome::NoRange { .. } => panic!("test server must support ranges here"),
        }
    }

    async fn extract_remote(
        src: Arc<HttpSource>,
        dest: &Path,
        cfg: Config,
    ) -> Result<ExtractReport> {
        let plan = plan_zip(&*src, &cfg).await?;
        extract_zip(src, plan, opts(dest, cfg, Arc::new(Collect::default()))).await
    }

    impl Collect {
        fn fetched(&self) -> Vec<u64> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    ProgressEvent::BytesFetched(n) => Some(*n),
                    _ => None,
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn a_large_entry_reports_its_bytes_while_it_downloads() {
        // One 12 MiB stored entry is a single unit. Counted only at its end, progress would
        // sit at zero for the whole download and the speed/ETA would be wrong.
        let big = pseudo_random(7, 12 * 1024 * 1024);
        let zip = zip_stored(&[
            ("big.bin", big.clone()),
            ("small.txt", compressible(1, 3_000)),
        ]);
        let (_s, src) = serve(zip, Behavior::default()).await;
        let cfg = Config {
            block_size: 256 * 1024,
            window_bytes: 4 * 1024 * 1024,
            connections: 2,
            ..Config::default()
        };
        let plan = plan_zip(&*src, &cfg).await.unwrap();
        let span_total: u64 = plan.entries.iter().map(|e| e.span.len()).sum();
        let progress = Arc::new(Collect::default());
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("o");
        extract_zip(src, plan, opts(&dest, cfg, progress.clone()))
            .await
            .unwrap();
        let events = progress.fetched();
        assert!(
            events.len() >= 20,
            "big entry should report in many steps, got {events:?}"
        );
        assert!(events.iter().all(|n| *n <= 1024 * 1024), "{events:?}");
        assert_eq!(events.iter().sum::<u64>(), span_total, "no double counting");
        assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), big);
    }

    fn three() -> Files {
        vec![
            ("a.txt", compressible(1, 40_000)),
            ("sub/b.bin", pseudo_random(2, 9_000)),
            ("sub/deep/c.txt", compressible(3, 1_234)),
        ]
    }

    // ---- prepare ----

    fn replace_all(b: &mut [u8], from: &[u8], to: &[u8]) {
        assert_eq!(from.len(), to.len());
        let mut i = 0;
        while i + from.len() <= b.len() {
            if &b[i..i + from.len()] == from {
                b[i..i + from.len()].copy_from_slice(to);
                i += from.len();
            } else {
                i += 1;
            }
        }
    }

    async fn plan_mem(zip: &[u8]) -> ZipPlan {
        plan_zip(&MemSource::new(zip.to_vec()), &Config::default())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn prepare_rejects_zip_slip_before_creating_anything() {
        let mut z = zip_deflate(&[
            ("ok.txt", b"fine".to_vec()),
            ("xx/evil.txt", b"bad".to_vec()),
        ]);
        replace_all(&mut z, b"xx/evil.txt", b"../evil.txt");
        let plan = plan_mem(&z).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = prepare(
            &plan,
            &opts(&dest, Config::default(), Arc::new(Collect::default())),
        );
        assert!(matches!(r, Err(Error::UnsafePath(_))));
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "not even the root exists"
        );
    }

    #[tokio::test]
    async fn prepare_creates_dirs_and_empty_files_and_skips_symlinks() {
        let z = zip_stored(&[
            ("d/", vec![]),
            ("d/empty.txt", vec![]),
            ("real.txt", b"x".to_vec()),
            ("link", b"target".to_vec()),
        ]);
        let mut plan = plan_mem(&z).await;
        plan.entries
            .iter_mut()
            .find(|e| e.name == "link")
            .unwrap()
            .kind = EntryKind::Symlink;
        let tmp = tempfile::tempdir().unwrap();
        let progress = Arc::new(Collect::default());
        let p = prepare(
            &plan,
            &opts(&tmp.path().join("o"), Config::default(), progress.clone()),
        )
        .unwrap();
        assert_eq!((p.files, p.dirs, p.skipped), (1, 1, 1));
        assert_eq!(p.work.len(), 1);
        assert_eq!(p.work[0].0.name, "real.txt");
        assert!(tmp.path().join("o/d").is_dir());
        assert!(tmp.path().join("o/d/empty.txt").is_file());
        assert!(!tmp.path().join("o/link").exists());
        assert!(progress
            .warnings()
            .iter()
            .any(|w| w.contains("symlink") && w.contains("link")));
    }

    #[tokio::test]
    async fn prepare_rejects_unsupported_method_collisions_and_limits() {
        let z = zip_stored(&[("a.txt", b"aaaa".to_vec()), ("b.txt", b"bbbb".to_vec())]);
        let tmp = tempfile::tempdir().unwrap();
        let try_it = |plan: &ZipPlan, cfg: Config, name: &str| {
            let dest = tmp.path().join(name);
            let r = prepare(plan, &opts(&dest, cfg, Arc::new(Collect::default())));
            (r.map(|_| ()), dest.exists())
        };

        let mut plan = plan_mem(&z).await;
        plan.entries[0].method = Method::Other(14);
        let (r, created) = try_it(&plan, Config::default(), "m");
        assert!(matches!(r, Err(Error::Unsupported(_))) && !created);

        let mut plan = plan_mem(&z).await;
        plan.entries[1].name = "A.TXT".into();
        let (r, created) = try_it(&plan, Config::default(), "c");
        assert!(matches!(r, Err(Error::UnsafePath(_))) && !created);

        let plan = plan_mem(&z).await;
        let cfg = Config {
            max_entry_uncompressed: 3,
            ..Config::default()
        };
        let (r, created) = try_it(&plan, cfg, "l");
        assert!(matches!(r, Err(Error::LimitExceeded(_))) && !created);
    }

    // ---- end to end ----

    #[tokio::test]
    async fn three_file_deflate_zip_is_byte_identical() {
        let files = three();
        let (_s, src) = serve(zip_deflate(&files), Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let r = extract_remote(src, &tmp.path().join("o"), Config::default())
            .await
            .unwrap();
        assert_eq!(r.files, 3);
        assert_eq!(
            r.bytes_written,
            files.iter().map(|f| f.1.len() as u64).sum::<u64>()
        );
        assert_eq!(read_tree(&tmp.path().join("o")), expected(&files));
    }

    #[tokio::test]
    async fn stored_only_and_mixed_archives() {
        for zip in [zip_stored(&three()), zip_mixed(&three())] {
            let (_s, src) = serve(zip, Behavior::default()).await;
            let tmp = tempfile::tempdir().unwrap();
            extract_remote(src, &tmp.path().join("o"), Config::default())
                .await
                .unwrap();
            assert_eq!(read_tree(&tmp.path().join("o")), expected(&three()));
        }
    }

    #[tokio::test]
    async fn empty_file_empty_directory_and_unicode_names() {
        let files: Files = vec![
            ("empty_dir/", vec![]),
            ("zero.txt", vec![]),
            ("caf\u{e9}/\u{65e5}\u{672c}.txt", compressible(4, 500)),
        ];
        let (_s, src) = serve(zip_deflate(&files), Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let r = extract_remote(src, &tmp.path().join("o"), Config::default())
            .await
            .unwrap();
        assert_eq!((r.files, r.dirs), (2, 1));
        assert_eq!(read_tree(&tmp.path().join("o")), expected(&files));
    }

    #[tokio::test]
    async fn twenty_files_with_four_connections_use_about_one_request_each() {
        let owned: Vec<(String, Vec<u8>)> = (0..20)
            .map(|i| {
                (
                    format!("dir{}/file{i}.dat", i % 3),
                    compressible(i, 1_000 + i as usize * 3_777),
                )
            })
            .collect();
        let files: Vec<(&str, Vec<u8>)> =
            owned.iter().map(|(n, d)| (n.as_str(), d.clone())).collect();
        let (s, src) = serve(zip_deflate(&files), Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            connections: 4,
            ..Config::default()
        };
        let r = extract_remote(src, &tmp.path().join("o"), cfg)
            .await
            .unwrap();
        assert_eq!(r.files, 20);
        assert!(r.requests <= 20, "extraction used {} requests", r.requests);
        assert!(
            s.requests().len() <= 20 + 3,
            "server saw {}",
            s.requests().len()
        );
        assert_eq!(read_tree(&tmp.path().join("o")), expected(&files));
    }

    #[tokio::test]
    async fn flipped_compressed_byte_fails_and_leaves_no_file() {
        let mut z = zip_deflate(&three());
        let plan = plan_mem(&z).await;
        let e = plan.entries.iter().find(|e| e.name == "a.txt").unwrap();
        let s = e.span.start as usize;
        let hdr = 30
            + u16::from_le_bytes([z[s + 26], z[s + 27]]) as usize
            + u16::from_le_bytes([z[s + 28], z[s + 29]]) as usize;
        let at = s + hdr + e.compressed_size as usize / 2;
        z[at] ^= 0xFF;
        let (_s, src) = serve(z, Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let r = extract_remote(src, &tmp.path().join("o"), Config::default()).await;
        // Garbage may decode to fewer bytes (Corrupt/CRC) or more (the size guard stops it).
        assert!(
            matches!(
                r,
                Err(Error::Corrupt(_) | Error::CrcMismatch { .. } | Error::LimitExceeded(_))
            ),
            "{r:?}"
        );
        assert!(!tmp.path().join("o/a.txt").exists());
    }

    #[tokio::test]
    async fn local_and_central_name_mismatch_is_corrupt() {
        let mut z = zip_stored(&[("name_a.txt", b"data".to_vec())]);
        let first = z.windows(10).position(|w| w == b"name_a.txt").unwrap();
        z[first..first + 10].copy_from_slice(b"name_b.txt"); // local header only
        let (_s, src) = serve(z, Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let r = extract_remote(src, &tmp.path().join("o"), Config::default()).await;
        assert!(matches!(r, Err(Error::Corrupt(m)) if m.contains("mismatch")));
        assert!(!tmp.path().join("o/name_a.txt").exists());
    }

    #[tokio::test]
    async fn zip_slip_archive_writes_nothing_at_all() {
        let mut z = zip_deflate(&[
            ("ok.txt", b"fine".to_vec()),
            ("xx/evil.txt", b"bad".to_vec()),
        ]);
        replace_all(&mut z, b"xx/evil.txt", b"../evil.txt");
        let (_s, src) = serve(z, Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let r = extract_remote(src, &tmp.path().join("o"), Config::default()).await;
        assert!(matches!(r, Err(Error::UnsafePath(_))), "{r:?}");
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "nothing beside or inside root"
        );
    }

    #[tokio::test]
    async fn cancelling_mid_run_returns_cancelled() {
        let files: Files = vec![
            ("a.bin", pseudo_random(5, 2_000_000)),
            ("b.bin", pseudo_random(6, 2_000_000)),
        ];
        let b = Behavior {
            throttle_bps: Some(400_000),
            ..Behavior::default()
        };
        let (_s, src) = serve(zip_stored(&files), b).await;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        let plan = plan_zip(&*src, &cfg).await.unwrap();
        let o = opts(&tmp.path().join("o"), cfg, Arc::new(Collect::default()));
        let token = o.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            token.cancel();
        });
        let r = extract_zip(src, plan, o).await;
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        assert!(!tmp.path().join("o/a.bin").exists() && !tmp.path().join("o/b.bin").exists());
    }

    #[tokio::test]
    async fn sixteen_mib_stored_entry_is_fetched_in_many_ranges_without_double_download() {
        let big = pseudo_random(7, 16 * 1024 * 1024);
        let files: Files = vec![("big.bin", big.clone())];
        let zip = zip_stored(&files);
        let zip_len = zip.len() as u64;
        let (s, src) = serve(zip, Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            block_size: 1024 * 1024,
            ..Config::default()
        };
        let r = extract_remote(src, &tmp.path().join("o"), cfg)
            .await
            .unwrap();
        assert_eq!(r.files, 1);
        assert!(std::fs::read(tmp.path().join("o/big.bin")).unwrap() == big);
        let starts: std::collections::BTreeSet<String> = s
            .requests_for("/f.zip")
            .into_iter()
            .filter_map(|q| q.range)
            .map(|v| v.split('-').next().unwrap_or("").to_string())
            .collect();
        assert!(
            starts.len() >= 8,
            "only {} distinct range starts",
            starts.len()
        );
        assert!(
            s.bytes_served() <= zip_len + 100_000,
            "served {} for a {zip_len} byte archive",
            s.bytes_served()
        );
    }

    #[tokio::test]
    async fn range_less_server_is_reported_by_the_probe() {
        let s = TestServer::start().await;
        s.add_file(
            "/f.zip",
            zip_deflate(&three()),
            Behavior {
                ranges: false,
                ..Behavior::default()
            },
        );
        let url = reqwest::Url::parse(&s.url("/f.zip")).unwrap();
        let out = probe_with(
            &url,
            &Config::default(),
            ClientOptions {
                force_http1: false,
                no_proxy: true,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        // Mode A needs ranges; the CLI turns this into RangeUnsupported until Part 10 adds
        // the single-stream fallback.
        assert!(matches!(out, ProbeOutcome::NoRange { .. }));
    }

    // ---- resume ----

    /// Passes `ok` requests through, then fails every later one (a dropped network).
    struct FailAfter {
        inner: Arc<dyn RangeSource>,
        ok: std::sync::atomic::AtomicI64,
    }

    #[async_trait::async_trait]
    impl RangeSource for FailAfter {
        fn identity(&self) -> &SourceIdentity {
            self.inner.identity()
        }
        async fn read_range(&self, range: ByteRange) -> Result<::bytes::Bytes> {
            if self.ok.fetch_sub(1, Ordering::SeqCst) <= 0 {
                return Err(Error::HttpStatus(403)); // not retryable
            }
            self.inner.read_range(range).await
        }
        async fn read_suffix(&self, n: u64) -> Result<::bytes::Bytes> {
            self.inner.read_suffix(n).await
        }
        async fn open_full_stream(&self) -> Result<ByteStream> {
            self.inner.open_full_stream().await
        }
    }

    fn resume_cfg() -> Config {
        Config {
            connections: 2,
            unit_concurrency: 1,
            block_size: 256 * 1024,
            window_bytes: 1024 * 1024,
            batch_target: 512 * 1024,
            ..Config::default()
        }
    }

    fn twenty() -> Files {
        const NAMES: [&str; 20] = [
            "f00", "f01", "f02", "f03", "f04", "f05", "f06", "f07", "f08", "f09", "f10", "f11",
            "f12", "f13", "f14", "f15", "f16", "f17", "f18", "f19",
        ];
        NAMES
            .iter()
            .enumerate()
            .map(|(i, n)| (*n, pseudo_random(i as u64 + 1, 300_000)))
            .collect()
    }

    fn jopts(dest: &Path, cfg: Config, jo: JournalOptions) -> ExtractOptions {
        ExtractOptions {
            journal: Some(jo),
            ..opts(dest, cfg, Arc::new(Collect::default()))
        }
    }

    async fn mem_plan(zip: &[u8], cfg: &Config) -> (Arc<MemSource>, ZipPlan) {
        let src = Arc::new(MemSource::new(zip.to_vec()));
        let plan = plan_zip(&*src, cfg).await.unwrap();
        (src, plan)
    }

    /// First run dies after `ok` range requests. Returns (dest guard, dest path).
    async fn interrupted(zip: &[u8], ok: i64) -> (tempfile::TempDir, PathBuf) {
        let cfg = resume_cfg();
        let (src, plan) = mem_plan(zip, &cfg).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let failing = Arc::new(FailAfter {
            inner: src,
            ok: std::sync::atomic::AtomicI64::new(ok),
        });
        let r = extract_zip(failing, plan, jopts(&dest, cfg, JournalOptions::default())).await;
        assert!(r.is_err(), "the first run must fail");
        (tmp, dest)
    }

    #[tokio::test]
    async fn interrupted_run_keeps_a_journal_and_the_second_run_finishes() {
        let files = twenty();
        let zip = zip_stored(&files);
        let (_tmp, dest) = interrupted(&zip, 6).await;
        let (_, entries, _) = Journal::load(&dest.join(JOURNAL_DIR)).unwrap().unwrap();
        assert!(
            !entries.is_empty() && entries.len() < 20,
            "{}",
            entries.len()
        );

        let cfg = resume_cfg();
        let (src, plan) = mem_plan(&zip, &cfg).await;
        let full = extract_zip(
            src.clone(),
            plan.clone(),
            opts(
                &_tmp.path().join("full"),
                cfg.clone(),
                Arc::new(Collect::default()),
            ),
        )
        .await
        .unwrap();
        let r = extract_zip(src, plan, jopts(&dest, cfg, JournalOptions::default()))
            .await
            .unwrap();
        assert!(r.resumed_files >= entries.len() as u64, "{r:?}");
        assert_eq!(r.files, 20);
        assert!(
            r.requests < full.requests,
            "{} vs {}",
            r.requests,
            full.requests
        );
        assert_eq!(read_tree(&dest), expected(&files));
        assert!(
            !dest.join(JOURNAL_DIR).exists(),
            "journal removed on success"
        );
    }

    #[tokio::test]
    async fn changed_archive_is_refused_with_remote_changed() {
        let files = twenty();
        let (_tmp, dest) = interrupted(&zip_stored(&files), 6).await;
        let mut other = twenty();
        other[3].1[0] ^= 0xFF; // different content, same names and sizes
        let cfg = resume_cfg();
        let (src, plan) = mem_plan(&zip_stored(&other), &cfg).await;
        let r = extract_zip(src, plan, jopts(&dest, cfg, JournalOptions::default())).await;
        assert!(matches!(r, Err(Error::RemoteChanged)), "{r:?}");
    }

    #[tokio::test]
    async fn restart_overwrites_and_completes() {
        let files = twenty();
        let zip = zip_stored(&files);
        let (_tmp, dest) = interrupted(&zip, 6).await;
        let cfg = resume_cfg();
        let (src, plan) = mem_plan(&zip, &cfg).await;
        let jo = JournalOptions {
            restart: true,
            overwrite: false,
            ..JournalOptions::default()
        };
        let r = extract_zip(src, plan, jopts(&dest, cfg, jo)).await.unwrap();
        assert_eq!(r.resumed_files, 0);
        assert_eq!(read_tree(&dest), expected(&files));
    }

    #[tokio::test]
    async fn verify_refetches_a_corrupted_finished_file() {
        let files = twenty();
        let zip = zip_stored(&files);
        let (_tmp, dest) = interrupted(&zip, 6).await;
        let (_, entries, _) = Journal::load(&dest.join(JOURNAL_DIR)).unwrap().unwrap();
        let victim = entries[0].name.clone();
        let mut bytes = std::fs::read(dest.join(&victim)).unwrap();
        bytes[5] ^= 0xFF; // same size, wrong content
        std::fs::write(dest.join(&victim), bytes).unwrap();
        let cfg = resume_cfg();
        let (src, plan) = mem_plan(&zip, &cfg).await;
        let jo = JournalOptions {
            verify: true,
            ..JournalOptions::default()
        };
        extract_zip(src, plan, jopts(&dest, cfg, jo)).await.unwrap();
        assert_eq!(read_tree(&dest), expected(&files));
    }

    #[tokio::test]
    async fn without_a_journal_existing_files_are_not_overwritten() {
        let files = three();
        let zip = zip_stored(&files);
        let (src, plan) = mem_plan(&zip, &Config::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("a.txt"), b"mine").unwrap();
        let r = extract_zip(
            src,
            plan,
            opts(&dest, Config::default(), Arc::new(Collect::default())),
        )
        .await;
        assert!(r.is_err());
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"mine");
    }

    #[tokio::test]
    async fn archive_entry_inside_the_journal_dir_is_rejected_up_front() {
        let z = zip_stored(&[(".zipstream/x", b"1".to_vec())]);
        let (src, plan) = mem_plan(&z, &Config::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = extract_zip(
            src,
            plan,
            jopts(&dest, Config::default(), JournalOptions::default()),
        )
        .await;
        assert!(matches!(r, Err(Error::UnsafePath(_))), "{r:?}");
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn journal_dir_guard_ignores_letter_case() {
        // On a case-insensitive file system `.ZipStream` is the journal directory.
        let z = zip_stored(&[(".ZipStream/journal.jsonl", b"1".to_vec())]);
        let (src, plan) = mem_plan(&z, &Config::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = extract_zip(
            src,
            plan,
            jopts(&dest, Config::default(), JournalOptions::default()),
        )
        .await;
        assert!(matches!(r, Err(Error::UnsafePath(_))), "{r:?}");
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn space_check_refuses_before_writing_anything() {
        let cfg = Config::default();
        let files = three();
        let (src, plan) = mem_plan(&zip_stored(&files), &cfg).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let mut o = opts(&dest, cfg, Arc::new(Collect::default()));
        o.check_space = true;
        // 2% / 64 MiB margin on a tiny archive passes on any real disk...
        assert!(extract_zip(src.clone(), plan.clone(), o).await.is_ok());
        // ...and the check itself rejects when free space is below the margin.
        assert!(ensure_space(&dest, 1, Some(1000)).is_err());
    }
}
