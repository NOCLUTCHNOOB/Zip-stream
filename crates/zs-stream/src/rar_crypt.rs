//! Password-protected RAR, decoded by the pure-Rust `rars` crate.
//!
//! libarchive (used for every other RAR) cannot decrypt RAR, so an archive that needs a
//! password takes this path instead. `rars` wants a seekable source, so it is only used where
//! one exists: a link whose server honours range requests, or a file on this computer. A server
//! without ranges gets a message that says to download the file first.
//!
//! The decoder only *decodes*, like libarchive does for the other path: it is never given a
//! path. Every name goes through `sanitize_entry_path` and every file is written by `zs-sink`,
//! so traversal, overwrite, size and ratio checks are the ones every other format gets. Links
//! are skipped. The password is only handed to the decoder; nothing here stores or logs it.
//!
//! Resume is file level, as for the libarchive path: files an earlier run finished are decoded
//! through (a RAR may be solid) and not written again.
//!
//! Fetching: parsing the headers seeks across the archive, so it uses small windows and makes
//! no read-ahead. Once extraction starts the reader switches to large windows with several
//! fetched ahead, so a big archive is not limited to one slow connection.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bytes::Bytes;
use rars::{ArchiveReadOptions, ArchiveReader, AttrSource, ErrorKind, ExtractedEntryMeta};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use zs_core::{ByteRange, Error, ProgressEvent, ProgressSink, RangeSource, Result};
use zs_sink::{ensure_space, sanitize_entry_path, DestRoot, EntryWriter, LimitTracker, OpenMode};
use zs_zip::{CountingSource, ExtractOptions, ExtractReport};

use crate::earlier::{self, Earlier};
use crate::meter::Meter;
use crate::rar_scan::head_encrypted;

/// Window while the headers are parsed: they are small and spread across the archive.
const PARSE_WINDOW: u64 = 256 * 1024;
/// Never look further than this into a file to decide whether it is encrypted.
const HEAD_BYTES: u64 = 64 * 1024;
/// The largest RAR5 dictionary a member may ask for (the decoder allocates it).
const MAX_DICTIONARY: u64 = 2 * 1024 * 1024 * 1024;
/// Plain bytes decoded from the first protected member to check the password before anything
/// is written (RAR 3 and older have no password check value).
const TRIAL_BYTES: usize = 64 * 1024;

/// What the start of the file says about encryption (see [`head_encrypted`]). Reads at most
/// 64 KiB; a failure says nothing (the real extraction reports it properly).
pub async fn head_verdict(source: &dyn RangeSource) -> Option<bool> {
    let len = source.identity().total_len.min(HEAD_BYTES);
    if len == 0 {
        return None;
    }
    let head = source.read_range(ByteRange::new(0, len)).await.ok()?;
    head_encrypted(&head)
}

/// Whether the file starts like an encrypted RAR archive.
pub async fn encrypted(source: &dyn RangeSource) -> bool {
    head_verdict(source).await == Some(true)
}

/// What the reader reports to the rest of the run.
struct Link {
    compressed: Arc<AtomicU64>,
    progress: Arc<dyn ProgressSink>,
    /// The first real error of the source, kept because the decoder only sees an `io::Error`.
    failure: Arc<Mutex<Option<Error>>>,
    cancel: CancellationToken,
}

impl Link {
    fn fail(&self, e: Error) -> io::Error {
        let text = e.to_string();
        if let Ok(mut slot) = self.failure.lock() {
            if slot.is_none() {
                *slot = Some(e);
            }
        }
        io::Error::other(text)
    }
}

async fn fetch(src: Arc<dyn RangeSource>, start: u64, end: u64) -> Result<Bytes> {
    let range = ByteRange::new(start, end);
    let bytes = src.read_range(range).await?;
    if bytes.len() as u64 != range.len() {
        return Err(Error::Network("short range response".into()));
    }
    Ok(bytes)
}

/// `Read + Seek` over a `RangeSource`. Only for a blocking thread (it calls `block_on`).
struct ReadAhead {
    src: Arc<dyn RangeSource>,
    handle: Handle,
    len: u64,
    pos: u64,
    streaming: Arc<AtomicBool>,
    window: u64,
    ahead: usize,
    /// The window used while parsing.
    cur: Option<(u64, Bytes)>,
    /// Aligned windows used while extracting, fetched or on their way.
    ready: BTreeMap<u64, Bytes>,
    pending: BTreeMap<u64, JoinHandle<Result<Bytes>>>,
    link: Link,
}

impl ReadAhead {
    fn arrived(&mut self, start: u64, bytes: Bytes) {
        let n = bytes.len() as u64;
        self.link.compressed.fetch_add(n, Ordering::Relaxed);
        self.link.progress.on_event(ProgressEvent::BytesFetched(n));
        if self.streaming.load(Ordering::Acquire) {
            self.ready.insert(start, bytes);
        } else {
            self.cur = Some((start, bytes));
        }
    }

    fn fill_parse(&mut self) -> io::Result<()> {
        if let Some((start, b)) = &self.cur {
            if self.pos >= *start && self.pos < *start + b.len() as u64 {
                return Ok(());
            }
        }
        let end = (self.pos + PARSE_WINDOW).min(self.len);
        match self.handle.block_on(fetch(self.src.clone(), self.pos, end)) {
            Ok(b) => {
                self.arrived(self.pos, b);
                Ok(())
            }
            Err(e) => Err(self.link.fail(e)),
        }
    }

    fn fill(&mut self) -> io::Result<()> {
        if self.link.cancel.is_cancelled() {
            return Err(self.link.fail(Error::Cancelled));
        }
        if !self.streaming.load(Ordering::Acquire) {
            return self.fill_parse();
        }
        let start = self.pos - self.pos % self.window;
        if !self.ready.contains_key(&start) {
            let got = match self.pending.remove(&start) {
                Some(task) => match self.handle.block_on(task) {
                    Ok(r) => r,
                    Err(e) => Err(Error::Io(io::Error::other(format!(
                        "fetch task failed: {e}"
                    )))),
                },
                None => {
                    let end = (start + self.window).min(self.len);
                    self.handle.block_on(fetch(self.src.clone(), start, end))
                }
            };
            match got {
                Ok(b) => self.arrived(start, b),
                Err(e) => return Err(self.link.fail(e)),
            }
        }
        for k in 1..=self.ahead as u64 {
            let s = start + k * self.window;
            if s >= self.len {
                break;
            }
            if !self.ready.contains_key(&s) && !self.pending.contains_key(&s) {
                let end = (s + self.window).min(self.len);
                let task = self.handle.spawn(fetch(self.src.clone(), s, end));
                self.pending.insert(s, task);
            }
        }
        // Keep one window behind the cursor; drop (and cancel) the rest.
        let keep_from = start.saturating_sub(self.window);
        self.ready.retain(|k, _| *k >= keep_from);
        let stale: Vec<u64> = self.pending.range(..keep_from).map(|(k, _)| *k).collect();
        for k in stale {
            if let Some(task) = self.pending.remove(&k) {
                task.abort();
            }
        }
        Ok(())
    }

    fn current(&self) -> Option<(u64, &Bytes)> {
        if self.streaming.load(Ordering::Acquire) {
            let start = self.pos - self.pos % self.window;
            self.ready.get(&start).map(|b| (start, b))
        } else {
            self.cur.as_ref().map(|(s, b)| (*s, b))
        }
    }
}

impl Drop for ReadAhead {
    fn drop(&mut self) {
        for task in self.pending.values() {
            task.abort();
        }
    }
}

impl Read for ReadAhead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        self.fill()?;
        let Some((start, b)) = self.current() else {
            return Ok(0);
        };
        let off = (self.pos - start) as usize;
        let n = buf.len().min(b.len().saturating_sub(off));
        buf[..n].copy_from_slice(&b[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ReadAhead {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let new = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        match new {
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before the start",
            )),
        }
    }
}

/// Everything a writer needs while the decoder calls back, owned so it can outlive the call.
struct State {
    root: DestRoot,
    meter: Meter,
    limits: LimitTracker,
    progress: Arc<dyn ProgressSink>,
    earlier: Arc<Earlier>,
    mode: OpenMode,
    /// Declared sizes by raw name, in archive order (the callback does not carry a size).
    sizes: HashMap<Vec<u8>, VecDeque<u64>>,
    max_entries: u64,
    entries: u64,
    failure: Option<Error>,
    report: ExtractReport,
}

impl State {
    fn fail(&mut self, e: Error) -> io::Error {
        let text = e.to_string();
        if self.failure.is_none() {
            self.failure = Some(e);
        }
        io::Error::other(text)
    }
}

fn unix_mode(meta: &ExtractedEntryMeta) -> Option<u32> {
    match meta.attr_source {
        AttrSource::Unix => Some((meta.file_attr & 0o7777) as u32).filter(|m| m & 0o400 != 0),
        _ => None,
    }
}

/// Drops what is written to it (a finished file, or a directory) but still counts the bytes.
struct Discard {
    state: Rc<RefCell<State>>,
    seen: u64,
}

impl Write for Discard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.state.borrow_mut();
        self.seen += buf.len() as u64;
        match st.meter.produced(buf.len() as u64, self.seen) {
            Ok(()) => Ok(buf.len()),
            Err(e) => Err(st.fail(e)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct EntryOut {
    state: Rc<RefCell<State>>,
    writer: Option<Box<EntryWriter>>,
    index: usize,
    name: String,
    crc: crc32fast::Hasher,
    written: u64,
    mtime: Option<SystemTime>,
    mode: Option<u32>,
}

impl Write for EntryOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut st = self.state.borrow_mut();
        self.written += buf.len() as u64;
        let done = st
            .meter
            .produced(buf.len() as u64, self.written)
            .and_then(|()| match self.writer.as_mut() {
                Some(w) => w.write_all(buf),
                None => Ok(()),
            });
        match done {
            Ok(()) => {
                self.crc.update(buf);
                Ok(buf.len())
            }
            Err(e) => Err(st.fail(e)),
        }
    }

    /// Called once, after the last byte and the decoder's own checksum check.
    fn flush(&mut self) -> io::Result<()> {
        let Some(writer) = self.writer.take() else {
            return Ok(());
        };
        let mut st = self.state.borrow_mut();
        let finished = (*writer).finish(None, self.mtime, self.mode).and_then(|n| {
            st.earlier
                .record(self.index, &self.name, n, self.crc.clone().finalize())?;
            Ok(n)
        });
        match finished {
            Ok(n) => {
                st.progress.on_event(ProgressEvent::EntryDone {
                    path: self.name.clone(),
                    bytes: n,
                });
                st.report.files += 1;
                st.report.bytes_written += n;
                Ok(())
            }
            Err(e) => Err(st.fail(e)),
        }
    }
}

fn begin(st: &Rc<RefCell<State>>, meta: &ExtractedEntryMeta) -> Result<Box<dyn Write>> {
    let mut s = st.borrow_mut();
    s.entries += 1;
    if s.entries > s.max_entries {
        return Err(Error::LimitExceeded(format!(
            "more than {} entries",
            s.max_entries
        )));
    }
    let index = (s.entries - 1) as usize;
    let name = String::from_utf8_lossy(&meta.name).into_owned();
    let trimmed = name.trim_start_matches("./");
    let rel = if trimmed.is_empty() || trimmed == "." {
        None
    } else {
        Some(sanitize_entry_path(trimmed)?)
    };
    let mode = unix_mode(meta);
    if meta.is_directory {
        if let Some(rel) = rel {
            s.root.create_dir(&rel, mode)?;
            s.report.dirs += 1;
        }
        return Ok(Box::new(io::sink()));
    }
    let Some(rel) = rel else {
        return Err(Error::UnsafePath(format!(
            "file entry without a name: {name}"
        )));
    };
    let size = s.sizes.get_mut(&meta.name).and_then(|q| q.pop_front());
    if let Some(n) = size {
        s.limits.check_entry(n, n)?;
    }
    s.progress
        .on_event(ProgressEvent::EntryStarted { path: name.clone() });
    if let Some(n) = size {
        if s.earlier.finished(s.root.root(), index, &name, n, &rel) {
            s.root.resolve_file(&rel)?;
            s.progress.on_event(ProgressEvent::Resumed {
                entries: 1,
                compressed: 0,
            });
            s.report.files += 1;
            s.report.resumed_files += 1;
            s.report.resumed_bytes += n;
            drop(s);
            return Ok(Box::new(Discard {
                state: st.clone(),
                seen: 0,
            }));
        }
    }
    let writer = Box::new(s.root.create_file(&rel, size, s.mode)?);
    drop(s);
    Ok(Box::new(EntryOut {
        state: st.clone(),
        writer: Some(writer),
        index,
        name,
        crc: crc32fast::Hasher::new(),
        written: 0,
        mtime: meta.modified.and_then(|t| SystemTime::try_from(t).ok()),
        mode,
    }))
}

/// Maps the decoder's error. The decoder cannot always tell a wrong password from damage.
fn map_error(e: &rars::Error) -> Error {
    match e.kind() {
        ErrorKind::PasswordRequired => Error::PasswordRequired,
        ErrorKind::BadPassword => Error::WrongPassword,
        ErrorKind::ChecksumMismatch => {
            Error::Corrupt("RAR: checksum mismatch (wrong password or damaged data)".into())
        }
        ErrorKind::ResourceLimit => Error::LimitExceeded(format!("RAR: {e}")),
        ErrorKind::Cancelled => Error::Cancelled,
        ErrorKind::UnsafePath => Error::UnsafePath(format!("RAR: {e}")),
        ErrorKind::SourceChanged => Error::RemoteChanged,
        ErrorKind::UnsupportedFormat | ErrorKind::UnsupportedFeature => {
            Error::Unsupported(format!("RAR: {e}"))
        }
        ErrorKind::Io => Error::Io(io::Error::other(e.to_string())),
        _ => Error::Corrupt(format!("RAR: {e}")),
    }
}

fn join_error(e: tokio::task::JoinError) -> Error {
    Error::Io(io::Error::other(format!("extraction task failed: {e}")))
}

/// Extracts a password-protected RAR archive from a source that can read any range.
pub async fn extract_rar_encrypted(
    source: Arc<dyn RangeSource>,
    opts: ExtractOptions,
) -> Result<ExtractReport> {
    opts.cfg.validate()?;
    if opts.password.is_none() {
        return Err(Error::PasswordRequired);
    }
    let identity = source.identity().clone();
    let counting = Arc::new(CountingSource::new(source));
    let src: Arc<dyn RangeSource> = counting.clone();
    let handle = Handle::current();
    let job = tokio::task::spawn_blocking({
        let src = src.clone();
        move || run(src, handle, identity, opts)
    });
    let mut report = job.await.map_err(join_error)??;
    report.requests = counting.requests();
    Ok(report)
}

fn run(
    src: Arc<dyn RangeSource>,
    handle: Handle,
    identity: zs_core::SourceIdentity,
    opts: ExtractOptions,
) -> Result<ExtractReport> {
    let Some(password) = opts.password.as_ref() else {
        return Err(Error::PasswordRequired);
    };
    let compressed = Arc::new(AtomicU64::new(0));
    let failure: Arc<Mutex<Option<Error>>> = Arc::default();
    let streaming = Arc::new(AtomicBool::new(false));
    let reader = ReadAhead {
        src,
        handle,
        len: identity.total_len,
        pos: 0,
        streaming: streaming.clone(),
        window: opts.cfg.block_size.max(1024 * 1024),
        ahead: opts.cfg.connections.clamp(1, 8),
        cur: None,
        ready: BTreeMap::new(),
        pending: BTreeMap::new(),
        link: Link {
            compressed: compressed.clone(),
            progress: opts.progress.clone(),
            failure: failure.clone(),
            cancel: opts.cancel.clone(),
        },
    };
    let from_source = |e: rars::Error| -> Error {
        // A failed fetch reaches the decoder only as an I/O error; say what really happened.
        let source = failure.lock().ok().and_then(|mut s| s.take());
        if opts.cancel.is_cancelled() {
            Error::Cancelled
        } else {
            source.unwrap_or_else(|| map_error(&e))
        }
    };

    let read_opts = ArchiveReadOptions::with_password(password.as_str().as_bytes())
        .with_max_header_count(opts.cfg.max_entries)
        .with_max_member_output_bytes(opts.cfg.max_entry_uncompressed)
        .with_max_total_output_bytes(opts.cfg.max_total_uncompressed)
        .with_max_rar50_dictionary_bytes(MAX_DICTIONARY);
    let archive =
        ArchiveReader::read_reader_with_options(reader, read_opts).map_err(&from_source)?;

    // A file that ends before its end-of-archive block may have lost members, and the decoder
    // would extract what is left without saying so.
    if archive.truncation().is_some() {
        return Err(Error::Corrupt(
            "RAR: the archive ends before its end-of-archive block (truncated)".into(),
        ));
    }

    // The plan: nothing is written before it is known to be allowed.
    let limits = LimitTracker::new(&opts.cfg);
    let mut sizes: HashMap<Vec<u8>, VecDeque<u64>> = HashMap::new();
    let (mut files, mut total, mut links) = (0u64, 0u64, Vec::new());
    let mut first_protected = None;
    for (i, m) in archive.members().enumerate() {
        let meta = &m.meta;
        if meta.is_split_before || meta.is_split_after {
            return Err(Error::Unsupported(
                "multi-volume RAR archives are not supported".into(),
            ));
        }
        if meta.is_redirection {
            links.push(String::from_utf8_lossy(&meta.name).into_owned());
            continue;
        }
        if meta.is_directory {
            continue;
        }
        limits.check_entry(meta.unpacked_size, meta.unpacked_size)?;
        files += 1;
        total = total.saturating_add(meta.unpacked_size);
        sizes
            .entry(meta.name.clone())
            .or_default()
            .push_back(meta.unpacked_size);
        if first_protected.is_none() && meta.is_encrypted && meta.unpacked_size > 0 {
            first_protected = Some(i);
        }
    }
    if files + links.len() as u64 > opts.cfg.max_entries {
        return Err(Error::LimitExceeded(format!(
            "more than {} entries",
            opts.cfg.max_entries
        )));
    }
    for name in &links {
        opts.progress
            .on_event(ProgressEvent::Warning(format!("skipped link {name}")));
    }
    opts.progress.on_event(ProgressEvent::Planned {
        entries: files,
        compressed: identity.total_len,
        uncompressed: total,
    });

    // RAR 5 checks the password when it opens; older formats only show a wrong one when data
    // is decoded, so decode a little of the first protected file before anything is written.
    if let Some(i) = first_protected {
        let mut r = archive.open_member(i, read_opts).map_err(&from_source)?;
        let mut buf = vec![0u8; TRIAL_BYTES];
        let mut got = 0;
        while got < buf.len() {
            match r.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => return Err(from_source(rars::Error::from(e))),
            }
        }
    }

    // The same header as the libarchive path writes (which has no listing up front), so a run
    // that started on one path can be continued on the other: the identity of the file decides.
    let header = earlier::header("rar", &identity, 0, 0);
    let mut earlier = Earlier::load(&opts, &header)?;
    if opts.check_space {
        ensure_space(&opts.dest, total, None)?;
    }
    earlier.start(&opts, &header)?;
    let mode = earlier.mode;
    let owned = std::mem::take(&mut earlier.owned);
    let root =
        DestRoot::new(&opts.dest, opts.sink.clone())?.tracking(earlier.journal.as_ref(), owned);
    let earlier = Arc::new(earlier);
    let state = Rc::new(RefCell::new(State {
        root,
        meter: Meter::new(
            &opts.cfg,
            compressed,
            opts.cancel.clone(),
            opts.dest.clone(),
            opts.check_space,
        ),
        limits,
        progress: opts.progress.clone(),
        earlier: earlier.clone(),
        mode,
        sizes,
        max_entries: opts.cfg.max_entries,
        entries: 0,
        failure: None,
        report: ExtractReport {
            skipped: links.len() as u64,
            ..ExtractReport::default()
        },
    }));

    streaming.store(true, Ordering::Release);
    let result = {
        let st = state.clone();
        archive.extract_to_with_options(read_opts, move |meta| {
            begin(&st, meta).map_err(|e| {
                let text = e.to_string();
                if let Ok(mut s) = st.try_borrow_mut() {
                    if s.failure.is_none() {
                        s.failure = Some(e);
                    }
                }
                rars::Error::from(io::Error::other(text))
            })
        })
    };
    let ours = state.borrow_mut().failure.take();
    match result {
        Ok(()) => {
            let report = std::mem::take(&mut state.borrow_mut().report);
            drop(state);
            if let Ok(e) = Arc::try_unwrap(earlier) {
                e.succeeded()?;
            }
            Ok(report)
        }
        Err(e) => {
            earlier.failed();
            Err(ours.unwrap_or_else(|| from_source(e)))
        }
    }
}
