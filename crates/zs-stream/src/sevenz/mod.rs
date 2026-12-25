//! 7z extraction: one unit per folder. A non-solid archive has many small folders and
//! extracts in parallel; a solid one has few large folders and behaves like a streamed
//! archive with an ordered multi-connection reader. The same scheduler handles both.

pub mod folder;
pub mod plan;
pub mod remote_seek;
pub mod resume;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use zs_core::{ByteRange, Error, ProgressEvent, ProgressSink, RangeSource, Result};
use zs_reader::{ConnectionGate, OrderedRangeReader, ReaderParams};
use zs_sink::{ensure_space, DestRoot};
use zs_zip::units::memory_plan;
use zs_zip::{CountingSource, ExtractOptions, ExtractReport};

use crate::earlier::{self, Earlier};
use folder::{run_folder, Buffered, FolderCtx, ForwardSeek};
use plan::{build_plan, plan_crc, read_archive, sz_password, FolderPlan, Kind};
use resume::{method_of, run_resumable, select_start, Method, ResumeCtx, Start, FOLDER_KEY};

fn join_error(e: tokio::task::JoinError) -> Error {
    Error::Io(std::io::Error::other(format!("task failed: {e}")))
}

/// Whether a 7z archive needs a password: its header is encrypted or one of its folders is.
/// Reads only the header. Anything else that goes wrong counts as "no", since extraction
/// reports it properly.
pub async fn needs_password(source: Arc<dyn RangeSource>, cfg: &zs_core::Config) -> bool {
    let (handle, cfg) = (tokio::runtime::Handle::current(), cfg.clone());
    tokio::task::spawn_blocking(move || match read_archive(source, handle, &cfg, None) {
        Err(Error::PasswordRequired) => true,
        Err(_) => false,
        Ok((archive, _)) => archive
            .blocks
            .iter()
            .any(|b| b.coders.iter().any(plan::is_aes)),
    })
    .await
    .unwrap_or(false)
}

/// Extracts the 7z archive behind `src` into `opts.dest`.
///
/// With `opts.journal` set, files a run finishes are recorded, and a later run keeps them: a
/// folder whose files are all finished is not downloaded at all, and in a folder that is only
/// partly finished the finished files are decoded through but not written again. A big
/// folder compressed with LZMA2 (where 7-Zip left restart points) or not compressed at all
/// also saves its position as it goes, and a later run carries on from there (see `resume`).
/// Any other file that was being written when the run stopped starts again.
pub async fn extract_sevenz(
    src: Arc<dyn RangeSource>,
    opts: ExtractOptions,
) -> Result<ExtractReport> {
    opts.cfg.validate()?;
    let counting = Arc::new(CountingSource::new(src));
    let source: Arc<dyn RangeSource> = counting.clone();
    let total_len = source.identity().total_len;
    let handle = tokio::runtime::Handle::current();

    // Header: a few requests, parsed on a blocking thread.
    let (archive, header_requests) = {
        let (s, h, cfg, pw) = (
            source.clone(),
            handle.clone(),
            opts.cfg.clone(),
            opts.password.clone(),
        );
        tokio::task::spawn_blocking(move || read_archive(s, h, &cfg, pw.as_ref()))
            .await
            .map_err(join_error)??
    };
    let plan = build_plan(
        archive,
        total_len,
        header_requests,
        &opts.cfg,
        opts.password.as_ref(),
    )?;
    opts.progress.on_event(ProgressEvent::Planned {
        entries: plan.archive.files.len() as u64,
        compressed: plan.total_pack,
        uncompressed: plan.total_unpack,
    });

    // What an earlier run finished (before anything is written).
    let header = earlier::header(
        "7z",
        source.identity(),
        plan.archive.files.len() as u64,
        plan_crc(&plan.archive),
    );
    let header_requests = plan.header_requests;
    let mut earlier = Earlier::load(&opts, &header)?;
    let finished: HashSet<usize> = plan
        .folders
        .iter()
        .flat_map(|f| f.files.iter())
        .filter(|fe| {
            fe.kind == Kind::File
                && earlier.finished(&opts.dest, fe.index, &fe.name, fe.size, &fe.rel)
        })
        .map(|fe| fe.index)
        .collect();
    let finished_bytes: u64 = plan
        .folders
        .iter()
        .flat_map(|f| f.files.iter())
        .filter(|fe| finished.contains(&fe.index))
        .map(|fe| fe.size)
        .sum();
    if opts.check_space {
        ensure_space(
            &opts.dest,
            plan.total_unpack.saturating_sub(finished_bytes),
            None,
        )?;
    }
    earlier.start(&opts, &header)?;
    let mode = earlier.mode;
    let owned = std::mem::take(&mut earlier.owned);
    let root = Arc::new(
        DestRoot::new(&opts.dest, opts.sink.clone())?.tracking(earlier.journal.as_ref(), owned),
    );
    let earlier = Arc::new(earlier);
    let finished = Arc::new(finished);
    let result = extract_planned(
        plan,
        &opts,
        source,
        root,
        earlier.clone(),
        finished,
        finished_bytes,
        mode,
    )
    .await;
    let result = result.map(|mut report| {
        report.requests = counting.requests().saturating_sub(header_requests);
        report
    });
    match result {
        Ok(report) => {
            if let Ok(e) = Arc::try_unwrap(earlier) {
                e.succeeded()?;
            }
            Ok(report)
        }
        Err(e) => {
            earlier.failed();
            Err(e)
        }
    }
}

/// Everything after the plan: the entries that need no data, then the folders.
#[allow(clippy::too_many_arguments)]
async fn extract_planned(
    plan: plan::SevenPlan,
    opts: &ExtractOptions,
    source: Arc<dyn RangeSource>,
    root: Arc<DestRoot>,
    earlier: Arc<Earlier>,
    finished: Arc<HashSet<usize>>,
    finished_bytes: u64,
    mode: zs_sink::OpenMode,
) -> Result<ExtractReport> {
    let handle = tokio::runtime::Handle::current();
    let mut report = ExtractReport::default();
    for (rel, m) in &plan.dirs {
        root.create_dir(rel, *m)?;
        report.dirs += 1;
    }
    for f in &plan.empty_files {
        let w = root.create_file(&f.rel, Some(0), mode)?;
        w.finish(f.crc, f.mtime, f.unix_mode)?;
        report.files += 1;
    }
    for name in &plan.skipped_symlinks {
        report.skipped += 1;
        opts.progress
            .on_event(ProgressEvent::Warning(format!("skipped symlink {name}")));
    }

    // A folder whose files an earlier run all finished is not downloaded again.
    let all_done = |f: &FolderPlan| {
        let mut files = f.files.iter().filter(|fe| fe.kind == Kind::File).peekable();
        files.peek().is_some() && files.all(|fe| finished.contains(&fe.index))
    };
    let mut skipped_pack: u64 = plan
        .folders
        .iter()
        .filter(|f| all_done(f))
        .map(|f| f.pack_range.len())
        .sum();

    // Folders that can be continued, and where an earlier run left each of them.
    // Every name the archive uses, directories (and the ones above each file) included: a
    // working name must not land on any of them.
    let taken: Arc<HashSet<String>> = Arc::new({
        let mut names = HashSet::new();
        let rels = plan
            .folders
            .iter()
            .flat_map(|f| f.files.iter())
            .chain(plan.empty_files.iter())
            .map(|fe| &fe.rel)
            .chain(plan.dirs.iter().map(|(rel, _)| rel));
        for rel in rels {
            let name = rel.to_unix_string().to_lowercase();
            let mut above = name.as_str();
            while let Some(i) = above.rfind('/') {
                above = &above[..i];
                names.insert(above.to_string());
            }
            names.insert(name);
        }
        names
    });
    let methods: HashMap<usize, Method> = plan
        .folders
        .iter()
        .filter(|f| !all_done(f))
        .filter_map(|f| method_of(f, &plan.archive, opts.cfg.checkpoint_min).map(|m| (f.index, m)))
        .collect();
    let starts: Arc<HashMap<usize, Start>> = Arc::new(if earlier.saved().is_empty() {
        HashMap::new()
    } else {
        let jobs: Vec<(FolderPlan, Method)> = plan
            .folders
            .iter()
            .filter_map(|f| methods.get(&f.index).map(|m| (f.clone(), *m)))
            .collect();
        let (root, finished, taken, saved) = (
            root.clone(),
            finished.clone(),
            taken.clone(),
            earlier.saved().clone(),
        );
        // Reads back the files' saved parts to check them: not on an async thread.
        tokio::task::spawn_blocking(move || {
            let mut found = HashMap::new();
            for (folder, method) in jobs {
                if let Some(s) = select_start(&folder, method, &saved, &finished, &root, &taken)? {
                    found.insert(folder.index, s);
                }
            }
            Ok::<_, Error>(found)
        })
        .await
        .map_err(join_error)??
    });
    let continued: u64 = starts.values().map(|s| s.c).sum();
    skipped_pack += continued;
    if !finished.is_empty() || continued > 0 {
        report.files += finished.len() as u64;
        report.resumed_files = finished.len() as u64;
        report.resumed_bytes = finished_bytes;
        opts.progress.on_event(ProgressEvent::Resumed {
            entries: finished.len() as u64,
            compressed: skipped_pack,
        });
    }

    let password = Arc::new(sz_password(opts.password.as_ref()));
    let gate = ConnectionGate::new(opts.cfg.connections);
    let child = opts.cancel.child_token();
    let mem = memory_plan(&opts.cfg, plan.folders.len());
    let archive = plan.archive.clone();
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

    let stale: Vec<_> = plan
        .folders
        .iter()
        .filter(|f| !methods.contains_key(&f.index))
        .filter(|f| earlier.saved().contains_key(&(FOLDER_KEY + f.index)))
        .flat_map(|f| f.files.iter())
        // Only names that can be working files: never one that is an entry of the archive.
        .filter(|fe| resume::partial_ok(fe, &taken))
        .map(|fe| fe.rel.clone())
        .collect();
    for folder in plan.folders {
        if all_done(&folder) {
            continue;
        }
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
        // From a saved position on, only the rest of the packed stream is fetched.
        let start = starts.get(&folder.index).cloned();
        let range = ByteRange::new(
            folder.pack_range.start + start.as_ref().map_or(0, |s| s.c),
            folder.pack_range.end,
        );
        let blocks = range.len().div_ceil(opts.cfg.block_size.max(1)) as usize;
        let params = ReaderParams {
            range,
            block_size: opts.cfg.block_size,
            window_blocks: mem.window_blocks.min(blocks.max(2)),
            workers: opts.cfg.connections.min(blocks).max(1),
            hedge_after: Duration::from_secs(3),
            adaptive: None,
            steal: false,
        };
        let reader = OrderedRangeReader::spawn(source.clone(), params, gate.clone(), child.clone());
        let method = methods.get(&folder.index).copied();
        let every = opts.cfg.checkpoint_every;
        let (root, progress, archive, handle, earlier, finished, password, taken) = (
            root.clone(),
            opts.progress.clone(),
            archive.clone(),
            handle.clone(),
            earlier.clone(),
            finished.clone(),
            password.clone(),
            taken.clone(),
        );
        set.spawn(async move {
            tokio::task::spawn_blocking(move || {
                decode_folder(
                    &folder,
                    reader.into_blocking_read(handle),
                    &FolderCtx {
                        root: &root,
                        progress: progress.as_ref(),
                        mode,
                        archive: &archive,
                        earlier: Some(earlier.as_ref()),
                        finished: &finished,
                        password: &password,
                        resume: method.map(|method| ResumeCtx {
                            method,
                            start: start.as_ref(),
                            taken: &taken,
                            every,
                        }),
                    },
                )
            })
            .await
            .map_err(join_error)?
        });
    }
    if first_err.is_some() {
        child.cancel();
    }
    while let Some(res) = set.join_next().await {
        record(res, &mut report, &mut first_err);
        if first_err.is_some() {
            child.cancel();
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => {
            // An earlier run left a working file for a folder this run could not continue
            // (so it wrote the real files): now it is only in the way.
            for rel in &stale {
                root.remove_partial(rel);
            }
            Ok(report)
        }
    }
}

/// Counts bytes as they are read and reports them in chunks, so a big folder moves the
/// progress bar while it downloads instead of only when it finishes.
struct Counted<'a, R> {
    inner: R,
    sink: &'a dyn ProgressSink,
    counted: &'a Cell<u64>,
    pending: u64,
}

const REPORT_EVERY: u64 = 256 * 1024;

impl<R> Counted<'_, R> {
    fn flush(&mut self) {
        if self.pending > 0 {
            self.counted.set(self.counted.get() + self.pending);
            self.sink
                .on_event(ProgressEvent::BytesFetched(self.pending));
            self.pending = 0;
        }
    }
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pending += n as u64;
        if self.pending >= REPORT_EVERY {
            self.flush();
        }
        Ok(n)
    }
}

impl<R> Drop for Counted<'_, R> {
    fn drop(&mut self) {
        self.flush();
    }
}

fn decode_folder<R: Read>(folder: &FolderPlan, pack: R, ctx: &FolderCtx<'_>) -> Result<(u64, u64)> {
    let counted = Cell::new(0u64);
    let mut pack = Counted {
        inner: pack,
        sink: ctx.progress,
        counted: &counted,
        pending: 0,
    };
    let out = if let Some(rc) = &ctx.resume {
        run_resumable(folder, pack, ctx, rc)?
    } else if folder.random_access {
        let mut data = Vec::new();
        pack.read_to_end(&mut data)
            .map_err(zs_zip::decode::io_to_error)?;
        drop(pack);
        run_folder(
            folder,
            &mut Buffered::new(data, folder.pack_range.start),
            ctx,
        )?
    } else {
        run_folder(
            folder,
            &mut ForwardSeek::new(pack, folder.pack_range.start),
            ctx,
        )?
    };
    // Whatever the decoder never pulled through the reader still counts as fetched. A folder
    // continued from a saved position only fetched what comes after it.
    let skipped = ctx.resume.as_ref().and_then(|r| r.start).map_or(0, |s| s.c);
    let rest = folder
        .pack_range
        .len()
        .saturating_sub(skipped)
        .saturating_sub(counted.get());
    if rest > 0 {
        ctx.progress.on_event(ProgressEvent::BytesFetched(rest));
    }
    Ok(out)
}
