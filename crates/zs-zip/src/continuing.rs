//! Continuing a big entry after a restart. While such an entry is decoded, its position is
//! saved in the journal every so often; a later run checks what is on disk against that
//! position and fetches only the rest. Stored entries continue anywhere; deflate continues
//! at a block boundary, where the decoder's whole state is a few bits and the last 32 KiB of
//! output (which is in the file). Zstd offers no such point, so its compressed data is kept
//! in a `.zscache` file instead: a later run decodes that again (no network) and fetches only
//! what came after it.

use std::cell::Cell;
use std::collections::HashSet;
use std::io::{self, Read, Take};
use std::sync::atomic::{AtomicU64, Ordering};

use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY,
};
use miniz_oxide::inflate::core::{decompress, BlockBoundaryState, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;
use zs_core::{ByteRange, Error, Result};
use zs_sink::{
    dos_to_system_time, Checkpoint, EntryWriter, Journal, RelPath, CACHE_SUFFIX, PARTIAL_SUFFIX,
};

use crate::decode::io_to_error;
use crate::local::read_local_header;
use crate::plan::{Method, ZipEntryPlan};
use crate::units::UnitCtx;

/// Deflate refers back at most this far.
pub const WINDOW: usize = 32 * 1024;
const CHUNK: usize = 64 * 1024;
/// Output ring of the inflater: a power of two, at least `WINDOW`.
const RING: usize = 128 * 1024;
/// File names longer than this are left alone, so the working name stays legal.
const LONGEST_NAME: usize = 200;

/// A checked position to continue an entry from.
pub struct Start {
    pub saved: Checkpoint,
    /// The last `WINDOW` bytes already written (fewer if the file is shorter).
    pub window: Vec<u8>,
}

/// Whether positions are worth saving (and possible) for this entry. `taken` holds the
/// lower-cased names of the archive's entries: ours must not collide with one.
pub fn can_continue(e: &ZipEntryPlan, rel: &RelPath, min: u64, taken: &HashSet<String>) -> bool {
    let name = rel.to_unix_string();
    let partial = format!("{name}{PARTIAL_SUFFIX}").to_lowercase();
    let cache = format!("{name}{CACHE_SUFFIX}").to_lowercase();
    matches!(e.method, Method::Stored | Method::Deflate | Method::Zstd)
        // A protected file starts again if stopped: its cipher state is not saved.
        && !e.encryption.is_encrypted()
        && e.compressed_size >= min
        && rel
            .components()
            .last()
            .is_some_and(|n| n.len() <= LONGEST_NAME)
        && !taken.contains(&partial)
        && !taken.contains(&cache)
}

/// Whether a saved position makes sense for this entry (the journal is only a file on disk).
pub fn plausible(saved: &Checkpoint, e: &ZipEntryPlan) -> bool {
    let data_end = saved.data_start.checked_add(e.compressed_size);
    saved.name == e.name
        && saved.data_start > e.span.start
        && data_end.is_some_and(|end| end <= e.span.end)
        && saved.consumed < e.compressed_size
        && saved.len <= e.uncompressed_size
        && saved.bits < 8
        && saved.cache == (e.method == Method::Zstd)
        && (e.method != Method::Stored || saved.consumed == saved.len)
}

/// The part of the archive still needed for a continued entry.
pub fn rest_of(saved: &Checkpoint, e: &ZipEntryPlan) -> ByteRange {
    ByteRange::new(saved.data_start + saved.consumed, e.span.end)
}

struct Saver<'a> {
    journal: &'a Journal,
    entry: &'a ZipEntryPlan,
    path: String,
    data_start: u64,
    every: u64,
    next: u64,
    /// Output length at the last saved position.
    last: u64,
}

impl Saver<'_> {
    fn due(&self, written: u64) -> bool {
        written >= self.next
    }

    fn save(&mut self, writer: &mut EntryWriter, consumed: u64, bits: u8, buf: u8) -> Result<()> {
        // The data first (forced to disk only in durable mode), then the note.
        let (len, crc) = writer.save_position(self.journal.is_durable())?;
        self.journal.checkpoint(&Checkpoint {
            part: self.entry.index,
            name: self.entry.name.clone(),
            path: self.path.clone(),
            data_start: self.data_start,
            consumed,
            len,
            crc,
            bits,
            bit_buf: buf,
            cache: false,
            at: 0,
        })?;
        self.next = len.saturating_add(self.every);
        self.last = len;
        Ok(())
    }
}

/// How decoding stopped short.
enum Stopped {
    /// The data is wrong: what was written is useless.
    Bad(Error),
    /// Anything else (network, disk full, cancelled): keep what was written.
    Interrupted(Error),
}

fn bad(e: &ZipEntryPlan, what: &str) -> Stopped {
    Stopped::Bad(Error::Corrupt(format!("{}: {what}", e.name)))
}

fn from_write(e: Error) -> Stopped {
    match e {
        Error::LimitExceeded(_) => Stopped::Bad(e),
        _ => Stopped::Interrupted(e),
    }
}

fn copy_stored<R: Read>(
    data: &mut Take<R>,
    writer: &mut EntryWriter,
    saver: &mut Saver<'_>,
    mut consumed: u64,
) -> std::result::Result<(), Stopped> {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match data.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                // A stored entry can be continued from any byte: keep exactly what is there.
                if consumed > saver.last {
                    let _ = saver.save(writer, consumed, 0, 0);
                }
                return Err(Stopped::Interrupted(io_to_error(e)));
            }
        };
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(from_write)?;
        consumed += n as u64;
        if saver.due(consumed) && data.limit() > 0 {
            saver
                .save(writer, consumed, 0, 0)
                .map_err(Stopped::Interrupted)?;
        }
    }
    if consumed != saver.entry.compressed_size {
        return Err(Stopped::Interrupted(Error::Corrupt(format!(
            "{}: truncated stored data",
            saver.entry.name
        ))));
    }
    Ok(())
}

fn inflate<R: Read>(
    data: &mut Take<R>,
    writer: &mut EntryWriter,
    saver: &mut Saver<'_>,
    start: Option<&Start>,
) -> std::result::Result<(), Stopped> {
    let entry = saver.entry;
    let mut state = Box::new(match start {
        Some(s) => DecompressorOxide::from_block_boundary_state(&BlockBoundaryState {
            num_bits: s.saved.bits,
            bit_buf: s.saved.bit_buf,
            ..BlockBoundaryState::default()
        }),
        None => DecompressorOxide::new(),
    });
    let mut ring = vec![0u8; RING];
    let (mut pos, mut consumed, mut written) = (0usize, 0u64, 0u64);
    if let Some(s) = start {
        let n = s.window.len().min(WINDOW);
        ring[..n].copy_from_slice(&s.window[s.window.len() - n..]);
        (pos, consumed, written) = (n, s.saved.consumed, s.saved.len);
    }
    let mut input = vec![0u8; CHUNK];
    let (mut from, mut to, mut ended) = (0usize, 0usize, false);
    loop {
        if from == to && !ended {
            to = data
                .read(&mut input)
                .map_err(|e| Stopped::Interrupted(io_to_error(e)))?;
            from = 0;
            ended = to == 0;
        }
        let mut flags = if ended { 0 } else { TINFL_FLAG_HAS_MORE_INPUT };
        if saver.due(written) {
            flags |= TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY;
        }
        let (status, used, made) = decompress(&mut state, &input[from..to], &mut ring, pos, flags);
        from += used;
        consumed += used as u64;
        writer
            .write_all(&ring[pos..pos + made])
            .map_err(from_write)?;
        written += made as u64;
        pos = (pos + made) & (RING - 1);
        match status {
            TINFLStatus::Done => return Ok(()),
            TINFLStatus::HasMoreOutput => {}
            TINFLStatus::NeedsMoreInput if !ended => {}
            // The decoder hands back whole bytes it looked ahead at, so `consumed` is exact.
            TINFLStatus::BlockBoundary => {
                if let Some(b) = state.block_boundary_state() {
                    saver
                        .save(writer, consumed, b.num_bits, b.bit_buf)
                        .map_err(Stopped::Interrupted)?;
                }
            }
            _ if ended && data.limit() > 0 => {
                return Err(Stopped::Interrupted(Error::Corrupt(format!(
                    "{}: the archive data ended early",
                    entry.name
                ))));
            }
            _ => return Err(bad(entry, "invalid deflate data")),
        }
    }
}

/// Decodes one entry, saving positions as it goes. `stream` starts at the entry's local
/// header, or, when continuing, at `rest_of(..).start`. It is read to the end of the span.
pub fn run<R: Read>(
    mut stream: R,
    entry: &ZipEntryPlan,
    rel: &RelPath,
    start: Option<&Start>,
    ctx: &UnitCtx<'_>,
    journal: &Journal,
) -> Result<u64> {
    if entry.method == Method::Zstd {
        return run_zstd(stream, entry, rel, start, ctx, journal);
    }
    let expected = Some(entry.uncompressed_size);
    let (mut writer, data_start, consumed) = match start {
        Some(s) => {
            let writer =
                ctx.root
                    .continue_partial(rel, expected, ctx.mode, s.saved.len, s.saved.crc)?;
            (writer, s.saved.data_start, s.saved.consumed)
        }
        None => {
            let writer = ctx.root.create_partial(rel, expected, ctx.mode)?;
            let header = read_local_header(&mut stream, entry.name.as_bytes())?;
            (writer, entry.span.start + header, 0)
        }
    };
    let done = start.map_or(0, |s| s.saved.len);
    let mut saver = Saver {
        journal,
        entry,
        path: rel.to_unix_string(),
        data_start,
        every: ctx.checkpoint_every.max(1),
        next: done.saturating_add(ctx.checkpoint_every.max(1)),
        last: done,
    };
    let mut data = (&mut stream).take(entry.compressed_size - consumed);
    let result = match entry.method {
        Method::Stored => copy_stored(&mut data, &mut writer, &mut saver, consumed),
        _ => inflate(&mut data, &mut writer, &mut saver, start),
    };
    match result {
        Ok(()) => {}
        Err(Stopped::Bad(e)) => {
            writer.discard();
            return Err(e);
        }
        Err(Stopped::Interrupted(e)) => return Err(e),
    }
    io::copy(&mut stream, &mut io::sink()).map_err(io_to_error)?;
    let mtime = dos_to_system_time(entry.dos_time.0, entry.dos_time.1);
    // Never apply a mode that would make the file unreadable for its owner.
    let mode = entry.unix_mode.filter(|m| m & 0o400 != 0);
    writer.finish(Some(entry.crc32), mtime, mode)
}

/// How much disk space may hold kept zstd data, over all the entries in progress. An entry
/// reserves its whole compressed size before it starts keeping data; if that does not fit it
/// keeps nothing (it cannot be continued), so the limit is never passed.
pub struct CachePool {
    limit: u64,
    used: AtomicU64,
}

impl CachePool {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            used: AtomicU64::new(0),
        }
    }

    fn reserve(&self, n: u64) -> bool {
        // (A compare-exchange loop: `fetch_update` is being renamed in newer Rust.)
        let mut used = self.used.load(Ordering::SeqCst);
        loop {
            let Some(total) = used.checked_add(n).filter(|t| *t <= self.limit) else {
                return false;
            };
            match self
                .used
                .compare_exchange(used, total, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => used = now,
            }
        }
    }

    /// Counts data that is already on disk, whatever the limit now is.
    fn take(&self, n: u64) {
        self.used.fetch_add(n, Ordering::SeqCst);
    }

    fn release(&self, n: u64) {
        let mut used = self.used.load(Ordering::SeqCst);
        loop {
            match self.used.compare_exchange(
                used,
                used.saturating_sub(n),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(now) => used = now,
            }
        }
    }
}

/// What the zstd decoder reads: the compressed data kept by an earlier run, then the rest
/// from the archive. Everything new is kept too, and its position is saved now and then.
struct Kept<'a, N: Read> {
    /// Data kept earlier that is still to be read.
    replay: Option<Take<Box<dyn Read>>>,
    net: Take<N>,
    /// Where the data is kept; `None` once keeping it failed (the entry then cannot be
    /// continued, which is all that is lost).
    keep: Option<EntryWriter>,
    journal: &'a Journal,
    entry: &'a ZipEntryPlan,
    path: String,
    data_start: u64,
    every: u64,
    next: u64,
    /// Bytes kept at the last saved position.
    saved: u64,
    /// Output bytes written so far.
    decoded: &'a Cell<u64>,
    /// The archive's data ended before the entry's did.
    cut: bool,
    pool: &'a CachePool,
    /// What this entry has reserved in `pool`.
    held: u64,
}

impl<N: Read> Drop for Kept<'_, N> {
    fn drop(&mut self) {
        self.pool.release(self.held);
    }
}

impl<N: Read> Kept<'_, N> {
    fn give_up(&mut self) {
        if let Some(k) = self.keep.take() {
            k.discard();
        }
        self.pool.release(self.held);
        self.held = 0;
    }

    fn save(&mut self) {
        let Some(keep) = self.keep.as_mut() else {
            return;
        };
        let done = keep
            .save_position(self.journal.is_durable())
            .and_then(|(len, crc)| {
                self.journal.checkpoint(&Checkpoint {
                    part: self.entry.index,
                    name: self.entry.name.clone(),
                    path: self.path.clone(),
                    data_start: self.data_start,
                    consumed: len,
                    len: self.decoded.get(),
                    crc,
                    bits: 0,
                    bit_buf: 0,
                    cache: true,
                    at: 0,
                })?;
                Ok(len)
            });
        match done {
            Ok(len) => {
                self.saved = len;
                self.next = len.saturating_add(self.every);
            }
            Err(_) => self.give_up(),
        }
    }

    /// When the run stops short: keep everything read so far, not only up to the last save.
    fn save_last(&mut self) {
        let more = self.keep.as_ref().is_some_and(|k| k.written() > self.saved);
        if more && self.net.limit() > 0 {
            self.save();
        }
    }
}

impl<N: Read> Read for Kept<'_, N> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(r) = self.replay.as_mut() {
            let n = r.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if r.limit() > 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the kept data is shorter than it was",
                ));
            }
            self.replay = None;
        }
        let n = self.net.read(buf)?;
        if n == 0 {
            self.cut = self.net.limit() > 0;
            return Ok(0);
        }
        if let Some(keep) = self.keep.as_mut() {
            if keep.write_all(&buf[..n]).is_err() {
                self.give_up();
            } else if keep.written() >= self.next && self.net.limit() > 0 {
                self.save();
            }
        }
        Ok(n)
    }
}

enum Failure {
    Read(io::Error),
    Write(Error),
}

/// A zstd entry. Its decoder cannot be saved, so the compressed data is kept in
/// `<name>.zscache`; a later run decodes that again and fetches only the rest. The decoded
/// file is made again each time, which costs disk and processor time but no network.
fn run_zstd<R: Read>(
    mut stream: R,
    entry: &ZipEntryPlan,
    rel: &RelPath,
    start: Option<&Start>,
    ctx: &UnitCtx<'_>,
    journal: &Journal,
) -> Result<u64> {
    let mut writer = ctx
        .root
        .create_partial(rel, Some(entry.uncompressed_size), ctx.mode)?;
    let every = ctx.checkpoint_every.max(1);
    let mut held = 0;
    let (data_start, consumed, keep, replay) = match start {
        Some(s) => {
            let keep = ctx
                .root
                .continue_cache(rel, s.saved.consumed, s.saved.crc)?;
            let old: Box<dyn Read> = Box::new(ctx.root.open_cache(rel)?);
            // It is on disk already, so it counts whatever the limit is now.
            held = entry.compressed_size;
            ctx.cache.take(held);
            (
                s.saved.data_start,
                s.saved.consumed,
                Some(keep),
                Some(old.take(s.saved.consumed)),
            )
        }
        None => {
            let header = read_local_header(&mut stream, entry.name.as_bytes())?;
            // Without room for the whole compressed entry, or if keeping it fails, this
            // entry just cannot be continued.
            let keep = if ctx.cache.reserve(entry.compressed_size) {
                held = entry.compressed_size;
                let made = ctx.root.create_cache(rel, ctx.mode).ok();
                if made.is_none() {
                    ctx.cache.release(held);
                    held = 0;
                }
                made
            } else {
                None
            };
            (entry.span.start + header, 0, keep, None)
        }
    };
    let decoded = Cell::new(0u64);
    let mut source = Kept {
        replay,
        net: (&mut stream).take(entry.compressed_size - consumed),
        keep,
        journal,
        entry,
        path: rel.to_unix_string(),
        data_start,
        every,
        next: consumed.saturating_add(every),
        saved: consumed,
        decoded: &decoded,
        cut: false,
        pool: ctx.cache,
        held,
    };
    // Only a cache this run made or continued is ours to delete: a file of that name that was
    // already there (and that we could not use) belongs to the user.
    let own_cache = source.keep.is_some();
    let outcome = {
        let mut decoder = zstd::stream::read::Decoder::new(&mut source).map_err(io_to_error)?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = match decoder.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => n,
                Err(e) => break Err(Failure::Read(e)),
            };
            if let Err(e) = writer.write_all(&buf[..n]) {
                break Err(Failure::Write(e));
            }
            decoded.set(writer.written());
        }
    };
    let stopped = outcome.err().map(|f| match f {
        Failure::Write(e) => from_write(e),
        Failure::Read(_) if source.cut => Stopped::Interrupted(Error::Corrupt(format!(
            "{}: the archive data ended early",
            entry.name
        ))),
        Failure::Read(e) => match io_to_error(e) {
            Error::Corrupt(m) => Stopped::Bad(Error::Corrupt(format!("{}: {m}", entry.name))),
            other => Stopped::Interrupted(other),
        },
    });
    match stopped {
        None => {}
        Some(Stopped::Bad(e)) => {
            writer.discard();
            drop(source);
            if own_cache {
                ctx.root.remove_cache(rel);
            }
            return Err(e);
        }
        Some(Stopped::Interrupted(e)) => {
            // The decoded file is made again next time; the compressed data is what is kept.
            source.save_last();
            return Err(e);
        }
    }
    drop(source);
    io::copy(&mut stream, &mut io::sink()).map_err(io_to_error)?;
    let mtime = dos_to_system_time(entry.dos_time.0, entry.dos_time.1);
    let mode = entry.unix_mode.filter(|m| m & 0o400 != 0);
    let done = writer.finish(Some(entry.crc32), mtime, mode);
    if own_cache {
        ctx.root.remove_cache(rel);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypt::{AesStrength, Encryption};
    use crate::plan::EntryKind;

    fn entry(encryption: Encryption) -> ZipEntryPlan {
        let size = 100 * 1024 * 1024;
        ZipEntryPlan {
            index: 0,
            name: "big.bin".into(),
            kind: EntryKind::File,
            method: Method::Deflate,
            compressed_size: size,
            uncompressed_size: size * 2,
            crc32: 0,
            local_offset: 0,
            span: ByteRange::new(0, size + 100),
            unix_mode: None,
            dos_time: (0, 0),
            flags: 0,
            encryption,
        }
    }

    #[test]
    fn a_protected_file_starts_again_when_stopped() {
        let rel = zs_sink::sanitize_entry_path("big.bin").unwrap();
        let taken = HashSet::new();
        let min = 16 * 1024 * 1024;
        assert!(can_continue(&entry(Encryption::None), &rel, min, &taken));
        assert!(!can_continue(
            &entry(Encryption::ZipCrypto),
            &rel,
            min,
            &taken
        ));
        let aes = Encryption::Aes {
            strength: AesStrength::Aes256,
            v2: true,
        };
        assert!(!can_continue(&entry(aes), &rel, min, &taken));
    }
}
