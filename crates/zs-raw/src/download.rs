//! The Mode C driver.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Error, ProgressEvent, ProgressSink, RangeSource, Result,
};
use zs_sink::{available_space, preallocate, Prealloc};

use crate::bitmap::BlockBitmap;
use crate::positional::{read_exact_at, write_all_at};
use crate::sidecar::Sidecar;

pub struct RawOptions {
    pub cfg: Config,
    pub out: PathBuf,
    /// Replace an existing output file and ignore any interrupted download.
    pub overwrite: bool,
    /// The finished file may replace an existing output file; an interrupted download is
    /// still continued.
    pub replace: bool,
    /// Work on `<out>.zsdl` and rename at the end.
    pub partial_suffix: bool,
    /// Expected CRC32 of the whole file.
    pub crc32: Option<u32>,
    pub progress: Arc<dyn ProgressSink>,
    pub cancel: CancellationToken,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RawReport {
    pub bytes: u64,
    pub blocks: u64,
    /// Blocks already present from an interrupted run.
    pub resumed_blocks: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn parent_of(p: &Path) -> &Path {
    match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    }
}

fn exists(p: &Path) -> bool {
    p.symlink_metadata().is_ok()
}

fn already_exists(p: &Path) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("{} already exists (use --overwrite)", p.display()),
    ))
}

fn check_space(dir: &Path, need: u64) -> Result<()> {
    if available_space(dir)? < need {
        return Err(Error::LimitExceeded(format!(
            "not enough free disk space: {need} bytes needed"
        )));
    }
    Ok(())
}

fn finish_crc(want: Option<u32>, got: u32, out: &Path) -> Result<()> {
    match want {
        Some(w) if w != got => Err(Error::CrcMismatch {
            path: out.display().to_string(),
        }),
        _ => Ok(()),
    }
}

struct Shared {
    src: Arc<dyn RangeSource>,
    file: Arc<File>,
    total: u64,
    block: u64,
    nblocks: usize,
    cursor: AtomicUsize,
    done: AtomicU64,
    bitmap: Mutex<BlockBitmap>,
    crcs: Mutex<Vec<Option<u32>>>,
    progress: Arc<dyn ProgressSink>,
    cancel: CancellationToken,
    abort_after: Option<u64>,
}

impl Shared {
    fn range_of(&self, i: usize) -> ByteRange {
        let start = i as u64 * self.block;
        ByteRange::new(start, (start + self.block).min(self.total))
    }

    /// Next unset block nobody has claimed.
    fn claim(&self) -> Option<usize> {
        loop {
            let i = self.cursor.fetch_add(1, Ordering::SeqCst);
            if i >= self.nblocks {
                return None;
            }
            if !lock(&self.bitmap).get(i) {
                return Some(i);
            }
        }
    }

    fn snapshot(&self, id: &Identity) -> Sidecar {
        Sidecar {
            total_len: self.total,
            block_size: self.block,
            etag: id.etag.clone(),
            last_modified: id.last_modified.clone(),
            bitmap: lock(&self.bitmap).clone(),
        }
    }
}

struct Identity {
    etag: Option<String>,
    last_modified: Option<String>,
}

async fn worker(sh: Arc<Shared>) -> Result<()> {
    while let Some(i) = sh.claim() {
        if sh.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if sh
            .abort_after
            .is_some_and(|k| sh.done.load(Ordering::SeqCst) >= k)
        {
            return Err(Error::Cancelled);
        }
        let r = sh.range_of(i);
        let data = tokio::select! {
            _ = sh.cancel.cancelled() => return Err(Error::Cancelled),
            d = sh.src.read_range(r) => d?,
        };
        if data.len() as u64 != r.len() {
            return Err(Error::Network(format!(
                "short block {i}: got {} of {} bytes",
                data.len(),
                r.len()
            )));
        }
        let file = sh.file.clone();
        let crc = tokio::task::spawn_blocking(move || -> Result<u32> {
            write_all_at(&file, &data, r.start)?;
            Ok(crc32fast::hash(&data))
        })
        .await
        .map_err(|e| Error::Io(std::io::Error::other(format!("write task failed: {e}"))))??;
        lock(&sh.bitmap).set(i);
        lock(&sh.crcs)[i] = Some(crc);
        sh.done.fetch_add(1, Ordering::SeqCst);
        sh.progress.on_event(ProgressEvent::BytesFetched(r.len()));
    }
    Ok(())
}

fn abort_hook() -> Option<u64> {
    #[cfg(feature = "test-hooks")]
    {
        std::env::var("ZIPSTREAM_TEST_ABORT_AFTER_BLOCKS")
            .ok()
            .and_then(|v| v.parse().ok())
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        None
    }
}

/// Whole-file CRC from per-block CRCs; blocks without one are read back from the file.
fn combined_crc(sh: &Shared) -> Result<u32> {
    let mut acc = crc32fast::Hasher::new();
    for i in 0..sh.nblocks {
        let r = sh.range_of(i);
        let known = lock(&sh.crcs)[i];
        let crc = match known {
            Some(c) => c,
            None => {
                let mut buf = vec![0u8; r.len() as usize];
                read_exact_at(&sh.file, &mut buf, r.start)?;
                crc32fast::hash(&buf)
            }
        };
        acc.combine(&crc32fast::Hasher::new_with_initial_len(crc, r.len()));
    }
    Ok(acc.finalize())
}

/// Downloads the object behind `src` with `cfg.connections` positional writers.
pub async fn download_raw(src: Arc<dyn RangeSource>, opts: RawOptions) -> Result<RawReport> {
    let cfg = &opts.cfg;
    cfg.validate()?;
    let id = src.identity().clone();
    let total = id.total_len;
    let block = cfg.block_size;
    let ident = Identity {
        etag: id.etag.clone(),
        last_modified: id.last_modified.clone(),
    };
    let sidecar_path = with_suffix(&opts.out, ".zsj");
    let work = if opts.partial_suffix {
        with_suffix(&opts.out, ".zsdl")
    } else {
        opts.out.clone()
    };
    let nblocks = usize::try_from(total.div_ceil(block))
        .map_err(|_| Error::LimitExceeded("file has too many blocks".into()))?;

    // With a separate working file, whatever sits at `out` is not ours.
    let may_replace = opts.overwrite || opts.replace;
    if opts.partial_suffix && !may_replace && exists(&opts.out) {
        return Err(already_exists(&opts.out));
    }

    // Resume or start fresh.
    let mut bitmap = BlockBitmap::new(nblocks);
    let mut resuming = false;
    if exists(&sidecar_path) && !opts.overwrite {
        let old = Sidecar::load(&sidecar_path)?;
        if old.total_len != total
            || old.etag != ident.etag
            || old.last_modified != ident.last_modified
        {
            return Err(Error::RemoteChanged);
        }
        if old.block_size != block {
            return Err(Error::Unsupported(
                "block size differs from the interrupted download; use --overwrite".into(),
            ));
        }
        let len_ok = std::fs::metadata(&work).is_ok_and(|m| m.len() == total);
        if !len_ok {
            return Err(Error::Corrupt(
                "interrupted download's file is missing or has the wrong size; use --overwrite"
                    .into(),
            ));
        }
        bitmap = old.bitmap;
        resuming = true;
    } else if !opts.overwrite && (exists(&opts.out) || exists(&work)) {
        return Err(already_exists(&opts.out));
    }
    if !resuming {
        check_space(parent_of(&work), total)?;
        let _ = std::fs::remove_file(&sidecar_path);
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(!resuming)
        .open(&work)?;
    if !resuming && preallocate(&file, total)? == Prealloc::SparseFallback {
        opts.progress.on_event(ProgressEvent::Warning(
            "could not reserve disk space up front; the file is sparse until written".into(),
        ));
    }

    let resumed_blocks = bitmap.count() as u64;
    let resumed_bytes: u64 = (0..nblocks)
        .filter(|i| bitmap.get(*i))
        .map(|i| block.min(total - i as u64 * block))
        .sum();
    if resumed_bytes > 0 {
        opts.progress.on_event(ProgressEvent::Resumed {
            entries: 0,
            compressed: resumed_bytes,
        });
    }
    let abort = opts.cancel.child_token();
    let sh = Arc::new(Shared {
        src,
        file: Arc::new(file),
        total,
        block,
        nblocks,
        cursor: AtomicUsize::new(0),
        done: AtomicU64::new(0),
        bitmap: Mutex::new(bitmap),
        crcs: Mutex::new(vec![None; nblocks]),
        progress: opts.progress.clone(),
        cancel: abort.clone(),
        abort_after: abort_hook(),
    });

    if total > 0 {
        // The sidecar exists before the first block lands.
        sh.snapshot(&ident).save(&sidecar_path)?;
        let stop = CancellationToken::new();
        let saver = {
            let (sh, stop, path) = (sh.clone(), stop.clone(), sidecar_path.clone());
            let ident = Identity {
                etag: ident.etag.clone(),
                last_modified: ident.last_modified.clone(),
            };
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {
                            let _ = sh.snapshot(&ident).save(&path);
                        }
                    }
                }
            })
        };
        let mut set = JoinSet::new();
        for _ in 0..cfg.connections.min(nblocks.max(1)) {
            set.spawn(worker(sh.clone()));
        }
        let mut first_err: Option<Error> = None;
        while let Some(res) = set.join_next().await {
            let r = res.unwrap_or_else(|e| {
                Err(Error::Io(std::io::Error::other(format!(
                    "worker failed: {e}"
                ))))
            });
            if let Err(e) = r {
                // A real failure outranks the Cancelled the other workers report.
                if first_err.is_none() || matches!(first_err, Some(Error::Cancelled)) {
                    first_err = Some(e);
                }
                abort.cancel();
            }
        }
        stop.cancel();
        let _ = saver.await;
        // Always leave the latest progress on disk, also after an error.
        sh.snapshot(&ident).save(&sidecar_path)?;
        if let Some(e) = first_err {
            return Err(e);
        }
        if lock(&sh.bitmap).next_unset(0).is_some() {
            return Err(Error::Corrupt(
                "download finished with missing blocks".into(),
            ));
        }
    }

    if opts.crc32.is_some() {
        let sh2 = sh.clone();
        let got = tokio::task::spawn_blocking(move || combined_crc(&sh2))
            .await
            .map_err(|e| Error::Io(std::io::Error::other(format!("crc task failed: {e}"))))??;
        finish_crc(opts.crc32, got, &opts.out)?;
    }
    sh.file.sync_all()?;
    // It may have appeared meanwhile. Keep the download so it can be finished elsewhere.
    if opts.partial_suffix && !may_replace && exists(&opts.out) {
        return Err(already_exists(&opts.out));
    }
    // Verification passed: only now does the file stop being "unfinished".
    let _ = std::fs::remove_file(&sidecar_path);
    if opts.partial_suffix {
        if may_replace {
            let _ = std::fs::remove_file(&opts.out);
        }
        std::fs::rename(&work, &opts.out)?;
    }
    Ok(RawReport {
        bytes: total,
        blocks: nblocks as u64,
        resumed_blocks,
    })
}

/// Server without range support: one sequential stream, no sidecar. `first` is what the probe
/// already received.
pub async fn download_sequential(
    first: Bytes,
    mut rest: ByteStream,
    total_len: Option<u64>,
    opts: RawOptions,
) -> Result<RawReport> {
    let work = if opts.partial_suffix {
        with_suffix(&opts.out, ".zsdl")
    } else {
        opts.out.clone()
    };
    if !(opts.overwrite || opts.replace) && (exists(&opts.out) || exists(&work)) {
        return Err(already_exists(&opts.out));
    }
    if let Some(n) = total_len {
        check_space(parent_of(&work), n)?;
    }
    let file = Arc::new(
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&work)?,
    );
    let result = async {
        let mut hasher = crc32fast::Hasher::new();
        let mut offset = 0u64;
        let mut next = Some(first);
        loop {
            let chunk = match next.take() {
                Some(c) => c,
                None => {
                    let item = tokio::select! {
                        _ = opts.cancel.cancelled() => return Err(Error::Cancelled),
                        i = rest.next() => i,
                    };
                    match item {
                        None => break,
                        Some(c) => c?,
                    }
                }
            };
            hasher.update(&chunk);
            let n = chunk.len() as u64;
            let f = file.clone();
            let at = offset;
            tokio::task::spawn_blocking(move || write_all_at(&f, &chunk, at))
                .await
                .map_err(|e| {
                    Error::Io(std::io::Error::other(format!("write task failed: {e}")))
                })??;
            offset += n;
            opts.progress.on_event(ProgressEvent::BytesFetched(n));
        }
        finish_crc(opts.crc32, hasher.finalize(), &opts.out)?;
        file.sync_all()?;
        Ok(offset)
    }
    .await;
    match result {
        Ok(bytes) => {
            if opts.partial_suffix {
                if opts.overwrite || opts.replace {
                    let _ = std::fs::remove_file(&opts.out);
                }
                std::fs::rename(&work, &opts.out)?;
            }
            Ok(RawReport {
                bytes,
                blocks: 1,
                resumed_blocks: 0,
            })
        }
        Err(e) => {
            // No sidecar here, so a leftover file would look complete.
            let _ = std::fs::remove_file(&work);
            Err(e)
        }
    }
}
