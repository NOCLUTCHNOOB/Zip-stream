//! RAR (v4 and v5) through the system libarchive, as one sequential stream.
//!
//! RAR has no central directory, so there is no entry parallelism: the bytes arrive through
//! the same source as the other Mode B containers (ordered parallel blocks on a ranged
//! server, one connection otherwise) and a single blocking thread feeds them to libarchive.
//! libarchive only *decodes*: it is never given a path. Every name goes through
//! `sanitize_entry_path` and every file is written by `zs-sink`, so the traversal, overwrite
//! and size checks are the same as for every other format.
//!
//! Resume: libarchive cannot restart in the middle of a (possibly solid) stream, so a later
//! run reads the archive again from its start. What it saves is the writing: files an earlier
//! run finished (the journal lists them and they are checked on disk) are decoded through and
//! not written again.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use compress_tools::{ArchiveContents, ArchiveIteratorBuilder};
use zs_core::{Container, Error, ProgressEvent, ProgressSink, Result};
use zs_net::ProbeOutcome;
use zs_sink::{sanitize_entry_path, DestRoot, LimitTracker, OpenMode, RelPath};

use crate::earlier::{self, Earlier};
use zs_zip::decode::io_to_error;
use zs_zip::{ExtractOptions, ExtractReport};

use crate::meter::Meter;
use crate::rar_scan::{Scan, SharedScan};
use crate::source::{open_stream, SourceError, Taps};

/// How many leading bytes of the stream are kept so libarchive may "seek back" to them.
const HEAD_CAP: u64 = 16 * 1024 * 1024;
/// Bytes read up front to look at the archive's main header.
const PEEK: usize = 64;

const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;

/// `Read + Seek` over a forward-only stream, which is what `compress-tools` asks for.
///
/// libarchive's RAR readers do not need random access, but `compress-tools` rewinds to
/// offset 0 after sniffing the first bytes, and libarchive 3.8.10+ asks for the stream's size
/// (`seek(0, END)`, then back to where it was) before reading entries.
///
/// Forward seeks are lazy: the cursor moves at once and the skipped bytes are read and dropped
/// only if something reads there, so a size query costs nothing. Seeking from the end works
/// when the total length is known ([`RewindHead::with_len`]). Backward seeks work to anywhere
/// at or after the stream's real position, and to earlier offsets only while everything read so
/// far fits in the first [`HEAD_CAP`] bytes, which are kept for replay. Anything else is an
/// error, so a change in libarchive's behaviour is reported instead of silently misreading the
/// archive.
pub struct RewindHead<R> {
    inner: R,
    head: Vec<u8>,
    /// Bytes taken from `inner` so far.
    taken: u64,
    /// Position of the virtual cursor (may be ahead of `taken` after a lazy forward seek).
    pos: u64,
    /// Total length of the stream, when known (for seeks from the end).
    len: Option<u64>,
    /// Sees every byte once, in order, as it is taken from `inner`.
    tap: Option<Scan>,
}

impl<R: Read> RewindHead<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            head: Vec::new(),
            taken: 0,
            pos: 0,
            len: None,
            tap: None,
        }
    }

    /// Declares the stream's length so seeks from the end work. It is honoured only when the
    /// whole stream fits in the replay window ([`HEAD_CAP`]): libarchive's format probes read
    /// the tail and then rewind to 0, which a forward-only stream can serve only from the kept
    /// head. Longer streams keep refusing seeks from the end, which libarchive handles.
    pub fn with_len(mut self, len: Option<u64>) -> Self {
        self.len = len.filter(|n| *n <= HEAD_CAP);
        self
    }

    pub fn with_tap(mut self, tap: Scan) -> Self {
        self.tap = Some(tap);
        self
    }

    /// Reads up to `n` bytes (fewer at the end of the stream) and puts the cursor back at 0.
    pub fn peek(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        let mut got = 0;
        while got < n {
            let k = self.read(&mut buf[got..])?;
            if k == 0 {
                break;
            }
            got += k;
        }
        buf.truncate(got);
        self.seek(SeekFrom::Start(0))?;
        Ok(buf)
    }

    fn can_replay(&self) -> bool {
        self.taken <= HEAD_CAP
    }

    /// Reads and drops bytes until the stream position reaches the cursor. Returns `true`
    /// when the stream ended first (the cursor is then left where it was asked to be).
    fn skip_to_cursor(&mut self) -> io::Result<bool> {
        let target = self.pos;
        self.pos = self.taken;
        let mut sink = [0u8; 16 * 1024];
        while self.pos < target {
            let want = ((target - self.pos) as usize).min(sink.len());
            if self.read(&mut sink[..want])? == 0 {
                self.pos = target;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl<R: Read> Read for RewindHead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos > self.taken && self.skip_to_cursor()? {
            return Ok(0); // the stream ended before the cursor
        }
        if self.pos < self.taken {
            // Replaying kept bytes (only possible while `head` holds everything taken).
            let start = self.pos as usize;
            let n = buf.len().min(self.head.len() - start);
            buf[..n].copy_from_slice(&self.head[start..start + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        let n = self.inner.read(buf)?;
        if let Some(tap) = &mut self.tap {
            tap.feed(&buf[..n]);
        }
        if self.can_replay() {
            let room = (HEAD_CAP - self.taken).min(n as u64) as usize;
            self.head.extend_from_slice(&buf[..room]);
        }
        self.taken += n as u64;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read> Seek for RewindHead<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let bad = |m: &'static str| io::Error::new(io::ErrorKind::InvalidInput, m);
        let target = match to {
            SeekFrom::Start(n) => n,
            SeekFrom::Current(d) => self
                .pos
                .checked_add_signed(d)
                .ok_or_else(|| bad("seek before the start"))?,
            SeekFrom::End(d) => match self.len {
                Some(len) => len
                    .checked_add_signed(d)
                    .ok_or_else(|| bad("seek before the start"))?,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "the archive stream has no known end to seek from",
                    ))
                }
            },
        };
        if target < self.taken && !self.can_replay() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "backward seek on a forward-only stream",
            ));
        }
        // At or ahead of the stream position the move is free; the skipped bytes are read
        // and dropped only if someone reads there. Earlier offsets replay the kept head.
        self.pos = target;
        Ok(target)
    }
}

/// libarchive converts RAR4 unicode names with the process's `LC_CTYPE`. In the plain `C`
/// locale (containers, cron, CI) that conversion crashes libarchive 3.7 on a name with
/// non-ASCII characters, and `compress-tools` only switches to "the environment's locale".
/// So when the environment does not name a UTF-8 locale this selects `C.UTF-8`, once, before
/// any extraction. Call it early (the CLI does so before starting its runtime): changing the
/// environment while other threads read it is not safe in general.
pub fn ensure_utf8_locale() {
    // macOS has no `C.UTF-8`; `en_US.UTF-8` ships with every install.
    #[cfg(target_os = "linux")]
    const UTF8_LOCALE: &str = "C.UTF-8";
    #[cfg(target_os = "macos")]
    const UTF8_LOCALE: &str = "en_US.UTF-8";
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
            let is_utf8 = |v: &str| {
                let v = v.to_ascii_lowercase();
                v.contains("utf-8") || v.contains("utf8")
            };
            let effective = get("LC_ALL")
                .or_else(|| get("LC_CTYPE"))
                .or_else(|| get("LANG"));
            if effective.is_some_and(|v| is_utf8(&v)) {
                return;
            }
            if get("LC_ALL").is_some() {
                std::env::set_var("LC_ALL", UTF8_LOCALE);
            } else {
                std::env::set_var("LC_CTYPE", UTF8_LOCALE);
            }
        });
    }
}

fn read_vint(b: &[u8], at: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *b.get(*at)?;
        *at += 1;
        v |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// True when the main header marks the file as one volume of a multi-volume set.
/// `head` is the start of the file (at least the signature and the main header's flags).
pub fn is_volume(head: &[u8]) -> bool {
    const RAR5: &[u8] = b"Rar!\x1a\x07\x01\x00";
    const RAR4: &[u8] = b"Rar!\x1a\x07\x00";
    if let Some(rest) = head.strip_prefix(RAR5) {
        // crc32, header size (vint), type (vint, 1 = main), header flags (vint), then the
        // optional extra-area and data sizes the flags announce, then archive flags (vint;
        // bit 0 = volume).
        let mut at = 4;
        let (Some(_size), Some(kind), Some(flags)) = (
            read_vint(rest, &mut at),
            read_vint(rest, &mut at),
            read_vint(rest, &mut at),
        ) else {
            return false;
        };
        if flags & 1 != 0 && read_vint(rest, &mut at).is_none() {
            return false;
        }
        if flags & 2 != 0 && read_vint(rest, &mut at).is_none() {
            return false;
        }
        let Some(archive) = read_vint(rest, &mut at) else {
            return false;
        };
        return kind == 1 && archive & 1 != 0;
    }
    if let Some(rest) = head.strip_prefix(RAR4) {
        // crc16, type (0x73 = main), flags (u16; bit 0 = volume).
        if rest.len() >= 5 && rest[2] == 0x73 {
            return u16::from_le_bytes([rest[3], rest[4]]) & 1 != 0;
        }
    }
    false
}

/// Maps what libarchive reports onto this crate's errors. libarchive only gives text, so the
/// classification is by keyword; anything unrecognised is treated as a corrupt archive.
pub fn map_archive_error(e: compress_tools::Error) -> Error {
    use compress_tools::Error as E;
    match e {
        E::Io(io) => io_to_error(io),
        E::Extraction { details, .. } => classify(&details),
        other => Error::Corrupt(format!("RAR: {other}")),
    }
}

fn classify(details: &str) -> Error {
    let d = details.to_ascii_lowercase();
    if ["passphrase", "password", "encrypt"]
        .iter()
        .any(|k| d.contains(k))
    {
        return Error::Unsupported("encrypted".into());
    }
    if d.contains("volume") || d.contains("multi-part") || d.contains("split") {
        return Error::Unsupported("multi-volume RAR archives are not supported".into());
    }
    if ["unsupported", "unavailable", "not supported"]
        .iter()
        .any(|k| d.contains(k))
    {
        return Error::Unsupported(format!("RAR: {details}"));
    }
    Error::Corrupt(format!("RAR: {details}"))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RarReport {
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub bytes_written: u64,
    pub resumed_files: u64,
    pub resumed_bytes: u64,
}

pub struct RarCtx<'a> {
    pub root: &'a DestRoot,
    pub meter: &'a mut Meter,
    pub limits: &'a LimitTracker,
    pub progress: &'a dyn ProgressSink,
    pub max_entries: u64,
    /// Length of the archive stream, when known (libarchive 3.8.10+ asks for it).
    pub total_len: Option<u64>,
    /// How files are opened (over what an earlier run left, or fresh).
    pub mode: OpenMode,
    /// The resume journal: finished files are skipped and new ones recorded.
    pub earlier: Option<&'a Earlier>,
}

enum Current {
    /// Skipped entry (link, special file, directory): any data is dropped.
    Skip,
    /// A file an earlier run finished: decoded through, never written.
    Finished { size: u64 },
    File {
        writer: Box<zs_sink::EntryWriter>,
        index: usize,
        crc: crc32fast::Hasher,
        name: String,
        written: u64,
        mtime: Option<std::time::SystemTime>,
        mode: Option<u32>,
    },
}

/// `st_mode` is `u16` on some platforms and `u32` on others.
fn mode_bits(m: impl Into<u32>) -> u32 {
    m.into()
}

fn rel_for(name: &str) -> Result<Option<RelPath>> {
    let trimmed = name.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    sanitize_entry_path(trimmed).map(Some)
}

fn warn_skip(ctx: &RarCtx<'_>, what: &str, name: &str) {
    ctx.progress
        .on_event(ProgressEvent::Warning(format!("skipped {what} {name}")));
}

/// Decodes the archive in `reader` and writes every regular file and directory. Blocking.
pub fn extract_rar_blocking<R: Read>(reader: R, ctx: &mut RarCtx<'_>) -> Result<RarReport> {
    ensure_utf8_locale();
    let shared: SharedScan = Arc::default();
    let mut shim = RewindHead::new(reader)
        .with_len(ctx.total_len)
        .with_tap(Scan::new(shared.clone()));
    let seekable_end = shim.len.is_some();
    let head = shim.peek(PEEK).map_err(io_to_error)?;
    if !(head.starts_with(b"Rar!\x1a\x07\x00") || head.starts_with(b"Rar!\x1a\x07\x01\x00")) {
        return Err(Error::Corrupt("RAR: missing RAR signature".into()));
    }
    let rar4 = head.starts_with(b"Rar!\x1a\x07\x00");
    if is_volume(&head) {
        return Err(Error::Unsupported(
            "multi-volume RAR archives are not supported".into(),
        ));
    }
    let result = ArchiveIteratorBuilder::new(shim)
        .mtree_format(false)
        .build()
        .map_err(map_archive_error)
        .and_then(|iter| run_entries(iter, ctx, &shared));
    // libarchive's text for an encrypted entry is not always recognisable; the header scan is.
    let (encrypted, truncated) = shared
        .lock()
        .map(|s| (s.encrypted, !s.ended && !s.lost))
        .unwrap_or((false, false));
    match result {
        Err(Error::Corrupt(_) | Error::Unsupported(_)) if encrypted => Err(Error::PasswordRequired),
        // libarchive 3.8.10+ cannot open a RAR4 archive without seeking from its end, and its
        // error text then names an unrelated format. Say what is actually going on.
        Err(Error::Corrupt(m)) if !seekable_end && rar4 && m.contains("7-Zip header") => {
            Err(Error::Unsupported(format!(
                "this libarchive needs a seekable source to open RAR4 archives; \
                 only RAR4 files up to {} MiB work through a forward-only stream \
                 (RAR5 is unaffected)",
                HEAD_CAP / (1024 * 1024)
            )))
        }
        // libarchive reports an archive cut between two entries as an empty tail.
        Ok(_) if truncated => Err(Error::Corrupt(
            "RAR: the archive ends before its end-of-archive block (truncated)".into(),
        )),
        other => other,
    }
}

fn run_entries<R: Read + Seek>(
    iter: compress_tools::ArchiveIterator<R>,
    ctx: &mut RarCtx<'_>,
    shared: &SharedScan,
) -> Result<RarReport> {
    let mut report = RarReport::default();
    let mut entries = 0u64;
    let mut current: Option<Current> = None;
    for item in iter {
        match item {
            ArchiveContents::StartOfEntry(name, st) => {
                entries += 1;
                if entries > ctx.max_entries {
                    return Err(Error::LimitExceeded(format!(
                        "more than {} entries",
                        ctx.max_entries
                    )));
                }
                let kind = mode_bits(st.st_mode) & S_IFMT;
                let size = u64::try_from(st.st_size).unwrap_or(0);
                let mode = Some(mode_bits(st.st_mode) & 0o7777).filter(|m| m & 0o400 != 0);
                let mtime = u64::try_from(st.st_mtime)
                    .ok()
                    .filter(|s| *s > 0)
                    .map(|s| UNIX_EPOCH + Duration::from_secs(s));
                // What the header says about links, which `stat` cannot show.
                let redirect = shared
                    .lock()
                    .ok()
                    .and_then(|mut s| s.take_for(&name))
                    .and_then(|h| h.redirect)
                    .filter(|_| kind != S_IFDIR);
                current = Some(match kind {
                    _ if redirect.is_some() => {
                        report.skipped += 1;
                        let what = match redirect {
                            Some(1 | 2) => "symlink",
                            Some(3) => "junction",
                            Some(4) => "hard link",
                            _ => "file copy",
                        };
                        warn_skip(ctx, what, &name);
                        Current::Skip
                    }
                    S_IFLNK => {
                        report.skipped += 1;
                        warn_skip(ctx, "symlink", &name);
                        Current::Skip
                    }
                    S_IFDIR => {
                        if let Some(rel) = rel_for(&name)? {
                            ctx.root.create_dir(&rel, mode)?;
                            report.dirs += 1;
                        }
                        Current::Skip
                    }
                    S_IFREG | 0 => {
                        let Some(rel) = rel_for(&name)? else {
                            return Err(Error::UnsafePath(format!(
                                "file entry without a name: {name}"
                            )));
                        };
                        ctx.limits.check_entry(size, size)?;
                        ctx.progress
                            .on_event(ProgressEvent::EntryStarted { path: name.clone() });
                        let index = (entries - 1) as usize;
                        if ctx
                            .earlier
                            .is_some_and(|e| e.finished(ctx.root.root(), index, &name, size, &rel))
                        {
                            ctx.root.resolve_file(&rel)?;
                            current = Some(Current::Finished { size });
                            continue;
                        }
                        let writer = Box::new(ctx.root.create_file(&rel, Some(size), ctx.mode)?);
                        Current::File {
                            writer,
                            index,
                            crc: crc32fast::Hasher::new(),
                            name,
                            written: 0,
                            mtime,
                            mode,
                        }
                    }
                    _ => {
                        report.skipped += 1;
                        warn_skip(ctx, "special file", &name);
                        Current::Skip
                    }
                });
            }
            ArchiveContents::DataChunk(buf) => {
                if let Some(Current::File {
                    writer,
                    written,
                    crc,
                    ..
                }) = &mut current
                {
                    let n = buf.len() as u64;
                    *written += n;
                    ctx.meter.produced(n, *written)?;
                    writer.write_all(&buf)?;
                    crc.update(&buf);
                } else {
                    ctx.meter.produced(buf.len() as u64, 0)?;
                }
            }
            ArchiveContents::EndOfEntry => match current.take() {
                Some(Current::File {
                    writer,
                    index,
                    crc,
                    name,
                    mtime,
                    mode,
                    ..
                }) => {
                    // `finish` refuses a file that ended short of its declared size.
                    let n = (*writer).finish(None, mtime, mode)?;
                    if let Some(e) = ctx.earlier {
                        e.record(index, &name, n, crc.finalize())?;
                    }
                    ctx.progress.on_event(ProgressEvent::EntryDone {
                        path: name,
                        bytes: n,
                    });
                    report.files += 1;
                    report.bytes_written += n;
                }
                Some(Current::Finished { size }) => {
                    ctx.progress.on_event(ProgressEvent::Resumed {
                        entries: 1,
                        compressed: 0,
                    });
                    report.files += 1;
                    report.resumed_files += 1;
                    report.resumed_bytes += size;
                }
                _ => {}
            },
            ArchiveContents::Err(e) => return Err(map_archive_error(e)),
        }
    }
    Ok(report)
}

/// Extracts a RAR archive from a probed source. See the module notes.
pub async fn extract_rar(outcome: ProbeOutcome, opts: ExtractOptions) -> Result<ExtractReport> {
    extract_rar_from(outcome, None, opts).await
}

/// As [`extract_rar`]. `seekable` is random access to the same bytes when the caller has it
/// (a file on this computer, whose `outcome` is only a stream).
///
/// An archive that needs a password cannot go through libarchive, which cannot decrypt RAR:
/// it is decoded by [`crate::rar_crypt`], which needs random access. Without a password such an
/// archive is refused with `PasswordRequired`; a password given for an archive that is not
/// encrypted is ignored.
pub async fn extract_rar_from(
    outcome: ProbeOutcome,
    seekable: Option<Arc<dyn zs_core::RangeSource>>,
    opts: ExtractOptions,
) -> Result<ExtractReport> {
    ensure_utf8_locale();
    opts.cfg.validate()?;
    let container = match &outcome {
        ProbeOutcome::Ranged { container, .. } | ProbeOutcome::NoRange { container, .. } => {
            *container
        }
    };
    if !matches!(container, Container::Rar4 | Container::Rar5) {
        return Err(Error::Unsupported(format!(
            "{container:?} is not a RAR archive"
        )));
    }
    // What the first bytes say (`None`: not enough to tell, e.g. a local file's empty first chunk).
    let mut enc = match &outcome {
        ProbeOutcome::Ranged { head, .. } => crate::rar_scan::head_encrypted(head),
        ProbeOutcome::NoRange { first_chunk, .. } => crate::rar_scan::head_encrypted(first_chunk),
    };
    if enc.is_none() {
        if let Some(source) = &seekable {
            enc = crate::rar_crypt::head_verdict(&**source).await;
        }
    }
    let has_password = opts.password.is_some();
    if enc == Some(true) && !has_password {
        return Err(Error::PasswordRequired);
    }
    if has_password && enc != Some(false) {
        match outcome {
            ProbeOutcome::Ranged { source, .. } => {
                return crate::rar_crypt::extract_rar_encrypted(Arc::new(source), opts).await;
            }
            ProbeOutcome::NoRange { .. } if seekable.is_some() => {
                if let Some(source) = seekable {
                    return crate::rar_crypt::extract_rar_encrypted(source, opts).await;
                }
            }
            ProbeOutcome::NoRange { .. } if enc == Some(true) => {
                return Err(Error::Unsupported(
                    "a password-protected RAR archive needs a server that supports range \
                     requests; download the file first, then extract the saved file"
                        .into(),
                ));
            }
            // Not known to be protected and no random access: the plain reader, which asks for
            // a password itself if it turns out to need one.
            ProbeOutcome::NoRange { .. } => {}
        }
        return extract_rar_stream(outcome, opts).await;
    }
    extract_rar_stream(outcome, opts).await
}

async fn extract_rar_stream(outcome: ProbeOutcome, opts: ExtractOptions) -> Result<ExtractReport> {
    let compressed = Arc::new(AtomicU64::new(0));
    let source_err: SourceError = Arc::default();
    let taps = Taps {
        compressed: compressed.clone(),
        err: source_err.clone(),
        progress: Some(opts.progress.clone()),
    };
    let opened = open_stream(outcome, &opts.cfg, &opts.cancel, taps).await;
    for note in &opened.notes {
        opts.progress.on_event(ProgressEvent::Warning(note.clone()));
    }
    // What an earlier run finished (nothing is written before this is known).
    let header = earlier::header("rar", &opened.identity, 0, 0);
    let mut earlier = Earlier::load(&opts, &header)?;
    earlier.start(&opts, &header)?;
    let mode = earlier.mode;
    let owned = std::mem::take(&mut earlier.owned);
    let earlier = Arc::new(earlier);
    opts.progress.on_event(ProgressEvent::Planned {
        entries: 0,
        compressed: opened.identity.total_len,
        uncompressed: 0,
    });

    // 0 means the server did not say how long the body is.
    let total_len = Some(opened.identity.total_len).filter(|n| *n > 0);
    let reader = opened.reader;
    let job_cancel = opts.cancel.clone();
    let job_earlier = earlier.clone();
    let job = tokio::task::spawn_blocking(move || -> Result<ExtractReport> {
        let root = DestRoot::new(&opts.dest, opts.sink.clone())?
            .tracking(job_earlier.journal.as_ref(), owned);
        let mut meter = Meter::new(
            &opts.cfg,
            compressed,
            opts.cancel.clone(),
            opts.dest.clone(),
            opts.check_space,
        );
        let limits = LimitTracker::new(&opts.cfg);
        let mut ctx = RarCtx {
            root: &root,
            meter: &mut meter,
            limits: &limits,
            progress: opts.progress.as_ref(),
            max_entries: opts.cfg.max_entries,
            total_len,
            mode,
            earlier: Some(job_earlier.as_ref()),
        };
        let r = extract_rar_blocking(reader, &mut ctx)?;
        Ok(ExtractReport {
            files: r.files,
            dirs: r.dirs,
            skipped: r.skipped,
            bytes_written: r.bytes_written,
            resumed_files: r.resumed_files,
            resumed_bytes: r.resumed_bytes,
            ..ExtractReport::default()
        })
    });
    let result = match job.await {
        Ok(r) => r,
        Err(e) => Err(Error::Io(io::Error::other(format!(
            "extraction task failed: {e}"
        )))),
    };
    // A failure of the source (or a cancel) wins over what libarchive made of it.
    let result = match result {
        Err(e) => {
            let source = source_err.lock().ok().and_then(|mut s| s.take());
            if job_cancel.is_cancelled() {
                Err(Error::Cancelled)
            } else {
                Err(source.unwrap_or(e))
            }
        }
        ok => ok,
    };
    match result {
        Ok(mut report) => {
            if let Some(c) = &opened.counting {
                report.requests = c.requests();
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn peek_then_replay_gives_the_same_bytes() {
        let d = data(100_000);
        let mut s = RewindHead::new(io::Cursor::new(d.clone()));
        let head = s.peek(64).unwrap();
        assert_eq!(head, d[..64]);
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        assert_eq!(all, d);
    }

    #[test]
    fn forward_seek_skips_and_far_back_seek_fails() {
        let n = HEAD_CAP as usize + 200_000;
        let d = data(n);
        let mut s = RewindHead::new(io::Cursor::new(d.clone()));
        let at = n - 1000;
        assert_eq!(s.seek(SeekFrom::Start(at as u64)).unwrap(), at as u64);
        let mut b = [0u8; 4];
        s.read_exact(&mut b).unwrap();
        assert_eq!(b, d[at..at + 4]);
        let e = s.seek(SeekFrom::Start(10)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
        // The length is unknown, so seeking from the end is refused.
        assert!(s.seek(SeekFrom::End(0)).is_err());
    }

    #[test]
    fn a_length_beyond_the_replay_window_is_ignored() {
        let mut s = RewindHead::new(io::Cursor::new(data(10))).with_len(Some(HEAD_CAP + 1));
        assert!(s.seek(SeekFrom::End(0)).is_err());
    }

    #[test]
    fn a_size_query_is_free_and_the_cursor_can_come_back() {
        let d = data(300_000);
        let mut s = RewindHead::new(io::Cursor::new(d.clone())).with_len(Some(300_000));
        let mut b = vec![0u8; 100_000];
        s.read_exact(&mut b).unwrap();
        // What libarchive 3.8.10+ does: seek to the end, then back to where it was.
        assert_eq!(s.seek(SeekFrom::End(0)).unwrap(), 300_000);
        assert_eq!(s.seek(SeekFrom::Start(100_000)).unwrap(), 100_000);
        assert_eq!(s.taken, 100_000, "the size query must not read the stream");
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, d[100_000..]);
    }

    #[test]
    fn reading_after_a_seek_to_the_end_drains_the_stream_through_the_tap() {
        let d = data(50_000);
        let mut s = RewindHead::new(io::Cursor::new(d)).with_len(Some(50_000));
        s.seek(SeekFrom::End(0)).unwrap();
        let mut b = [0u8; 8];
        assert_eq!(s.read(&mut b).unwrap(), 0);
        assert_eq!(s.taken, 50_000);
    }

    #[test]
    fn rewinding_inside_the_kept_head_works_repeatedly() {
        let d = data(1000);
        let mut s = RewindHead::new(io::Cursor::new(d.clone()));
        let mut b = vec![0u8; 500];
        s.read_exact(&mut b).unwrap();
        s.seek(SeekFrom::Start(100)).unwrap();
        let mut c = vec![0u8; 800];
        s.read_exact(&mut c).unwrap();
        assert_eq!(c, d[100..900]);
    }

    #[test]
    fn reading_past_the_end_after_a_far_seek_gives_eof() {
        let mut s = RewindHead::new(io::Cursor::new(data(10)));
        s.seek(SeekFrom::Start(100)).unwrap();
        let mut b = [0u8; 4];
        assert_eq!(s.read(&mut b).unwrap(), 0);
    }

    #[test]
    fn volume_flag_is_read_from_both_header_formats() {
        // RAR4: signature, crc16, type 0x73, flags 0x0001.
        let mut v4 = b"Rar!\x1a\x07\x00".to_vec();
        v4.extend_from_slice(&[0xcf, 0x90, 0x73, 0x01, 0x00, 0x0d, 0x00]);
        assert!(is_volume(&v4));
        v4[10] = 0x00;
        assert!(!is_volume(&v4));
        // RAR5: signature, crc32, size 0x0a, type 1, flags 0, archive flags 1.
        let mut v5 = b"Rar!\x1a\x07\x01\x00".to_vec();
        v5.extend_from_slice(&[0, 0, 0, 0, 0x0a, 0x01, 0x00, 0x01]);
        assert!(is_volume(&v5));
        v5[15] = 0;
        assert!(!is_volume(&v5));
        assert!(!is_volume(b"PK\x03\x04"));
        assert!(!is_volume(b"Rar!"));
    }

    #[test]
    fn libarchive_messages_map_to_the_documented_errors() {
        assert!(matches!(
            classify("Passphrase required for this entry"),
            Error::Unsupported(m) if m == "encrypted"
        ));
        assert!(matches!(
            classify("Encrypted file is unsupported"),
            Error::Unsupported(m) if m == "encrypted"
        ));
        assert!(matches!(
            classify("Multi-volume archives are not supported"),
            Error::Unsupported(m) if m.contains("multi-volume")
        ));
        assert!(matches!(
            classify("Truncated RAR file data"),
            Error::Corrupt(_)
        ));
    }
}
