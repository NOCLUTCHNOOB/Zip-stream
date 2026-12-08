//! 7z extraction: one unit per folder. A non-solid archive has many small folders and
//! extracts in parallel; a solid one has few large folders and behaves like a streamed
//! archive with an ordered multi-connection reader. The same scheduler handles both.

pub mod folder;
pub mod plan;
pub mod remote_seek;

use std::cell::Cell;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinSet;
use zs_core::{Error, ProgressEvent, ProgressSink, RangeSource, Result};
use zs_reader::{ConnectionGate, OrderedRangeReader, ReaderParams};
use zs_sink::{ensure_space, DestRoot, OpenMode};
use zs_zip::units::memory_plan;
use zs_zip::{CountingSource, ExtractOptions, ExtractReport};

use folder::{run_folder, Buffered, FolderCtx, ForwardSeek};
use plan::{build_plan, read_archive, FolderPlan};

fn join_error(e: tokio::task::JoinError) -> Error {
    Error::Io(std::io::Error::other(format!("task failed: {e}")))
}

/// Extracts the 7z archive behind `src` into `opts.dest`. Resume journals are not supported
/// for 7z yet; `opts.journal` only selects overwrite behaviour (`restart`).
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
        let (s, h, cfg) = (source.clone(), handle.clone(), opts.cfg.clone());
        tokio::task::spawn_blocking(move || read_archive(s, h, &cfg))
            .await
            .map_err(join_error)??
    };
    let plan = build_plan(archive, total_len, header_requests, &opts.cfg)?;
    opts.progress.on_event(ProgressEvent::Planned {
        entries: plan.archive.files.len() as u64,
        compressed: plan.total_pack,
        uncompressed: plan.total_unpack,
    });
    if opts.check_space {
        ensure_space(&opts.dest, plan.total_unpack, None)?;
    }

    // Everything that needs no data, after all names were validated by `build_plan`.
    let mode = match &opts.journal {
        Some(j) if j.restart || j.overwrite => OpenMode::Truncate,
        _ => OpenMode::CreateNew,
    };
    let root = Arc::new(DestRoot::new(&opts.dest, opts.sink.clone())?);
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

    for folder in plan.folders {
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
        let blocks = folder.pack_range.len().div_ceil(opts.cfg.block_size.max(1)) as usize;
        let params = ReaderParams {
            range: folder.pack_range,
            block_size: opts.cfg.block_size,
            window_blocks: mem.window_blocks.min(blocks.max(2)),
            workers: opts.cfg.connections.min(blocks).max(1),
            hedge_after: Duration::from_secs(3),
            adaptive: None,
            steal: false,
        };
        let reader = OrderedRangeReader::spawn(source.clone(), params, gate.clone(), child.clone());
        let (root, progress, archive, handle) = (
            root.clone(),
            opts.progress.clone(),
            archive.clone(),
            handle.clone(),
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
    report.requests = counting.requests().saturating_sub(plan.header_requests);
    match first_err {
        Some(e) => Err(e),
        None => Ok(report),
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
    let out = if folder.random_access {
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
    // Whatever the decoder never pulled through the reader still counts as fetched.
    let rest = folder.pack_range.len().saturating_sub(counted.get());
    if rest > 0 {
        ctx.progress.on_event(ProgressEvent::BytesFetched(rest));
    }
    Ok(out)
}
