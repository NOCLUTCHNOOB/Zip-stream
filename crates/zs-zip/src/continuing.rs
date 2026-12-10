//! Continuing a big entry after a restart. While such an entry is decoded, its position is
//! saved in the journal every so often; a later run checks what is on disk against that
//! position and fetches only the rest. Stored entries continue anywhere; deflate continues
//! at a block boundary, where the decoder's whole state is a few bits and the last 32 KiB of
//! output (which is in the file). Zstd offers no such point, so those start again.

use std::collections::HashSet;
use std::io::{self, Read, Take};

use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY,
};
use miniz_oxide::inflate::core::{decompress, BlockBoundaryState, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;
use zs_core::{ByteRange, Error, Result};
use zs_sink::{dos_to_system_time, Checkpoint, EntryWriter, Journal, RelPath, PARTIAL_SUFFIX};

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
    let partial = format!("{}{PARTIAL_SUFFIX}", rel.to_unix_string()).to_lowercase();
    matches!(e.method, Method::Stored | Method::Deflate)
        && e.compressed_size >= min
        && rel
            .components()
            .last()
            .is_some_and(|n| n.len() <= LONGEST_NAME)
        && !taken.contains(&partial)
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
