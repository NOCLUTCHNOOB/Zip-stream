//! Continuing inside a big 7z folder after a restart.
//!
//! A decoder cannot be stopped and picked up again in general, but two kinds of 7z folder
//! have places where a new decoder can start with nothing but a position:
//!
//! * **Copy** (no compression): the packed stream is the unpacked stream, so any offset works.
//! * **LZMA2**: a chunk that resets the dictionary (control byte `0x01` or `>= 0xE0`) starts
//!   a stream that depends on nothing before it. 7-Zip's multi-thread compressor writes one
//!   every few hundred MB (its block size), so a big archive made with it has many.
//!
//! While such a folder is decoded, those places are noted (by watching the chunk headers go
//! past; the decoder itself is untouched) and, every `checkpoint_every` bytes, the file being
//! written is cut exactly at one and the position is saved in the journal. A later run checks
//! that file against the saved length and CRC, asks the server only for what follows the
//! place in the packed stream, and decodes from there. Files before it are not downloaded.
//!
//! One LZMA2 stream with no resets (7-Zip with one thread), other methods, filters and
//! encryption are not covered: they start the folder again, as before.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read};
use std::rc::Rc;

use lzma_rust2::{lzma2_get_memory_usage, Lzma2Reader};
use sevenz_rust2::{Archive, EncoderMethod};
use zs_core::{Error, ProgressEvent, Result};
use zs_sink::{Checkpoint, DestRoot, EntryWriter, Journal, PARTIAL_SUFFIX};

use super::folder::{read_error, FolderCtx};
use super::plan::{FileEntry, FolderPlan, Kind, DECODER_MEMORY_KB};

const CHUNK: usize = 64 * 1024;
/// File names longer than this are left alone, so the working name stays legal.
const LONGEST_NAME: usize = 200;
/// Saved positions of folders are keyed `FOLDER_KEY + folder index` in the journal, far from
/// any file index, so finishing a file does not drop them.
pub const FOLDER_KEY: usize = usize::MAX / 2;
/// Places remembered at most, should the writer fall behind the decoder.
const MAX_POINTS: usize = 4096;

/// How a folder can be continued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Copy,
    /// With the dictionary size its header declares.
    Lzma2 {
        dict: u32,
    },
}

/// Whether (and how) `folder` can be continued: a single Copy or LZMA2 coder, no
/// encryption, and at least `min` bytes unpacked (smaller folders are not worth it).
pub fn method_of(folder: &FolderPlan, archive: &Archive, min: u64) -> Option<Method> {
    if folder.encrypted || folder.random_access || folder.unpack_size < min {
        return None;
    }
    let block = archive.blocks.get(folder.index)?;
    let [coder] = block.coders.as_slice() else {
        return None;
    };
    let id = coder.encoder_method_id();
    if id == EncoderMethod::ID_COPY {
        return (folder.pack_range.len() == folder.unpack_size).then_some(Method::Copy);
    }
    if id == EncoderMethod::ID_LZMA2 {
        let bits = u32::from(*coder.properties().first()?);
        if bits > 40 {
            return None;
        }
        let dict = if bits == 40 {
            u32::MAX
        } else {
            (2 | (bits & 1)) << (bits / 2 + 11)
        };
        // Over the memory limit the usual path reports it.
        if usize::try_from(lzma2_get_memory_usage(dict)).ok()? > DECODER_MEMORY_KB {
            return None;
        }
        return Some(Method::Lzma2 { dict });
    }
    None
}

/// A place in an LZMA2 stream that a new decoder can start at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    /// Offset in the packed stream.
    pub c: u64,
    /// Offset in the unpacked stream.
    pub u: u64,
}

pub type Points = Rc<RefCell<VecDeque<Point>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Control,
    Header {
        control: u8,
        got: usize,
        need: usize,
        buf: [u8; 5],
    },
    Data(u64),
    Done,
}

/// Reads LZMA2 chunk headers off the packed bytes that pass through, and notes every place
/// where the dictionary is reset. Starts at `c0` / `u0`, which must be such a place.
pub struct Lzma2Tracker<R> {
    inner: R,
    points: Points,
    c: u64,
    u: u64,
    state: State,
}

impl<R> Lzma2Tracker<R> {
    pub fn new(inner: R, points: Points, c0: u64, u0: u64) -> Self {
        Self {
            inner,
            points,
            c: c0,
            u: u0,
            state: State::Control,
        }
    }

    fn note(&self, p: Point) {
        let mut q = self.points.borrow_mut();
        q.push_back(p);
        while q.len() > MAX_POINTS {
            q.pop_front();
        }
    }

    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            match self.state {
                State::Done => {
                    self.c += data.len() as u64;
                    return;
                }
                State::Data(left) => {
                    let n = left.min(data.len() as u64);
                    self.c += n;
                    data = &data[n as usize..];
                    self.state = if n == left {
                        State::Control
                    } else {
                        State::Data(left - n)
                    };
                }
                State::Control => {
                    let b = data[0];
                    data = &data[1..];
                    let at = self.c;
                    self.c += 1;
                    self.state = match b {
                        1 | 2 => State::Header {
                            control: b,
                            got: 0,
                            need: 2,
                            buf: [0; 5],
                        },
                        0x80..=0xFF => State::Header {
                            control: b,
                            got: 0,
                            need: if b >= 0xC0 { 5 } else { 4 },
                            buf: [0; 5],
                        },
                        // The end marker, or something no decoder accepts.
                        _ => State::Done,
                    };
                    if b == 1 || b >= 0xE0 {
                        self.note(Point { c: at, u: self.u });
                    }
                }
                State::Header {
                    control,
                    got,
                    need,
                    mut buf,
                } => {
                    let take = (need - got).min(data.len());
                    buf[got..got + take].copy_from_slice(&data[..take]);
                    data = &data[take..];
                    self.c += take as u64;
                    let got = got + take;
                    if got < need {
                        self.state = State::Header {
                            control,
                            got,
                            need,
                            buf,
                        };
                        continue;
                    }
                    let low = u64::from(u16::from_be_bytes([buf[0], buf[1]]));
                    let (unpack, pack) = if control < 0x80 {
                        (low + 1, low + 1)
                    } else {
                        let high = u64::from(control & 0x1F);
                        (
                            ((high << 16) | low) + 1,
                            u64::from(u16::from_be_bytes([buf[2], buf[3]])) + 1,
                        )
                    };
                    self.u += unpack;
                    self.state = State::Data(pack);
                }
            }
        }
    }
}

impl<R: Read> Read for Lzma2Tracker<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(out)?;
        self.feed(&out[..n]);
        Ok(n)
    }
}

/// A saved position, checked against the disk and ready to start a folder from.
#[derive(Clone, Debug)]
pub struct Start {
    /// Offset in the folder's packed stream.
    pub c: u64,
    /// Offset in the folder's unpacked stream.
    pub u: u64,
    /// Index (in `FolderPlan::files`) of the file that offset is in.
    pub k: usize,
    pub saved: Checkpoint,
}

/// Whether file `fe` may be written under a working name (and so be continued).
pub fn partial_ok(fe: &FileEntry, taken: &HashSet<String>) -> bool {
    let name = fe.rel.to_unix_string();
    fe.kind == Kind::File
        && fe
            .rel
            .components()
            .last()
            .is_some_and(|n| n.len() <= LONGEST_NAME)
        && !taken.contains(&format!("{name}{PARTIAL_SUFFIX}").to_lowercase())
}

/// The saved position of `folder`, if the journal has one that still holds: the files
/// before it are finished, and the file it is in is on disk as far as the note says.
pub fn select_start(
    folder: &FolderPlan,
    method: Method,
    saved: &HashMap<usize, Checkpoint>,
    finished: &HashSet<usize>,
    root: &DestRoot,
    taken: &HashSet<String>,
) -> Result<Option<Start>> {
    let Some(ck) = saved.get(&(FOLDER_KEY + folder.index)) else {
        return Ok(None);
    };
    let pack = folder.pack_range;
    if ck.data_start != pack.start
        || ck.consumed >= pack.len()
        || ck.bits != 0
        || ck.cache
        || !ck.name.is_empty()
        || ck.at >= folder.unpack_size
        || (method == Method::Copy && ck.consumed != ck.at)
    {
        return Ok(None);
    }
    let mut off = 0u64;
    let mut found = None;
    for (k, fe) in folder.files.iter().enumerate() {
        let Some(end) = off.checked_add(fe.size) else {
            return Ok(None);
        };
        if end > ck.at {
            found = Some((k, off));
            break;
        }
        off = end;
    }
    let Some((k, off)) = found else {
        return Ok(None);
    };
    if ck.len != ck.at - off {
        return Ok(None);
    }
    let done = |fe: &FileEntry| fe.kind != Kind::File || finished.contains(&fe.index);
    if !folder.files[..k].iter().all(done) {
        return Ok(None);
    }
    let fe = &folder.files[k];
    if !done(fe) {
        if !partial_ok(fe, taken) {
            return Ok(None);
        }
        if ck.len > 0 && root.check_partial(&fe.rel, ck.len, ck.crc, 0)?.is_none() {
            return Ok(None);
        }
    }
    Ok(Some(Start {
        c: ck.consumed,
        u: ck.at,
        k,
        saved: ck.clone(),
    }))
}

/// What a run needs to save and use positions in one folder.
pub struct ResumeCtx<'a> {
    pub method: Method,
    pub start: Option<&'a Start>,
    /// Lower-cased names of the archive's entries, so a working name never collides.
    pub taken: &'a HashSet<String>,
    pub every: u64,
}

struct Saver<'a> {
    journal: Option<&'a Journal>,
    folder: &'a FolderPlan,
    every: u64,
    /// Unpacked offset of the last saved position.
    last: u64,
}

impl Saver<'_> {
    fn save(&mut self, writer: &mut EntryWriter, c: u64, u: u64) -> Result<()> {
        let Some(j) = self.journal else {
            return Ok(());
        };
        if u.saturating_sub(self.last) < self.every {
            return Ok(());
        }
        // The data first (forced to disk only in durable mode), then the note.
        let (len, crc) = writer.save_position(j.is_durable())?;
        j.checkpoint(&Checkpoint {
            part: FOLDER_KEY + self.folder.index,
            name: String::new(),
            path: String::new(),
            data_start: self.folder.pack_range.start,
            consumed: c,
            len,
            crc,
            bits: 0,
            bit_buf: 0,
            cache: false,
            at: u,
        })?;
        self.last = u;
        Ok(())
    }
}

/// Reads and drops `n` bytes.
fn discard(input: &mut dyn Read, n: u64) -> Result<()> {
    let got = io::copy(&mut input.take(n), &mut io::sink()).map_err(read_error)?;
    if got != n {
        return Err(Error::Corrupt(
            "7z: the compressed data ends early".to_string(),
        ));
    }
    Ok(())
}

/// Copies the rest of `fe` (which starts at unpacked offset `off`) into `writer`, saving a
/// position at the places the decoder offers.
#[allow(clippy::too_many_arguments)]
fn pump(
    input: &mut dyn Read,
    writer: &mut EntryWriter,
    fe: &FileEntry,
    off: u64,
    method: Method,
    points: &Points,
    saver: &mut Saver<'_>,
    can_save: bool,
) -> Result<()> {
    let mut buf = vec![0u8; CHUNK];
    while writer.written() < fe.size {
        let at = off + writer.written();
        if can_save && method == Method::Copy {
            // The packed offset is the unpacked one: any place will do.
            saver.save(writer, at, at)?;
        }
        let remaining = fe.size - writer.written();
        let want = usize::try_from(remaining).map_or(CHUNK, |r| r.min(CHUNK));
        let n = input.read(&mut buf[..want]).map_err(read_error)?;
        if n == 0 {
            return Err(Error::Corrupt(format!(
                "{}: the compressed data ends early",
                fe.name
            )));
        }
        let mut pos = 0usize;
        while pos < n {
            let cur = at + pos as u64;
            let next = {
                let mut q = points.borrow_mut();
                while q.front().is_some_and(|p| p.u < cur) {
                    q.pop_front();
                }
                q.front().copied()
            };
            match next {
                Some(p) if p.u < cur + (n - pos) as u64 => {
                    // The output is cut exactly here, so the file on disk ends where the
                    // new decoder will start.
                    let cut = (p.u - cur) as usize;
                    if cut > 0 {
                        writer.write_all(&buf[pos..pos + cut])?;
                        pos += cut;
                    }
                    points.borrow_mut().pop_front();
                    if can_save {
                        saver.save(writer, p.c, p.u)?;
                    }
                }
                _ => {
                    writer.write_all(&buf[pos..n])?;
                    pos = n;
                }
            }
        }
    }
    Ok(())
}

/// Decodes `folder` from `pack`, which is positioned at `rc.start`'s packed offset (or at the
/// start of the folder), writing every file and saving positions as it goes.
pub fn run_resumable<R: Read>(
    folder: &FolderPlan,
    pack: R,
    ctx: &FolderCtx<'_>,
    rc: &ResumeCtx<'_>,
) -> Result<(u64, u64)> {
    let points: Points = Rc::default();
    let (c0, u0) = rc.start.map_or((0, 0), |s| (s.c, s.u));
    let mut input: Box<dyn Read + '_> = match rc.method {
        Method::Copy => Box::new(pack),
        Method::Lzma2 { dict } => Box::new(Lzma2Reader::new(
            Lzma2Tracker::new(pack, points.clone(), c0, u0),
            dict,
            None,
        )),
    };
    let journal = ctx.earlier.and_then(|e| e.journal.as_deref());
    let mut saver = Saver {
        journal,
        folder,
        every: rc.every.max(1),
        last: u0,
    };
    let (mut count, mut bytes) = (0u64, 0u64);
    let mut off = 0u64;
    for (k, fe) in folder.files.iter().enumerate() {
        let end = off + fe.size;
        if end <= u0 {
            // Before the place the decoder started at: finished, and never downloaded.
            off = end;
            continue;
        }
        ctx.progress.on_event(ProgressEvent::EntryStarted {
            path: fe.name.clone(),
        });
        let from = off.max(u0);
        if fe.kind == Kind::Symlink {
            // Its bytes are part of the folder stream and must be consumed, never written.
            discard(&mut *input, end - from)?;
            off = end;
            continue;
        }
        if ctx.finished.contains(&fe.index) {
            // Finished in an earlier run: decoded through to reach the next file, not written.
            ctx.root.resolve_file(&fe.rel)?;
            discard(&mut *input, end - from)?;
            off = end;
            continue;
        }
        // Without a journal nothing is saved, so the usual direct write is enough.
        let partial = journal.is_some() && partial_ok(fe, rc.taken);
        let resumed = rc.start.filter(|s| s.k == k);
        let mut writer = match resumed {
            Some(s) if partial && s.saved.len > 0 => ctx.root.continue_partial(
                &fe.rel,
                Some(fe.size),
                ctx.mode,
                s.saved.len,
                s.saved.crc,
            )?,
            _ if partial => ctx.root.create_partial(&fe.rel, Some(fe.size), ctx.mode)?,
            _ => ctx.root.create_file(&fe.rel, Some(fe.size), ctx.mode)?,
        };
        if off + writer.written() != from {
            return Err(Error::Corrupt(format!(
                "{}: the saved position does not fit the file",
                fe.name
            )));
        }
        pump(
            &mut *input,
            &mut writer,
            fe,
            off,
            rc.method,
            &points,
            &mut saver,
            partial,
        )?;
        // The CRC of the whole file, which the journal records.
        let (_, crc) = writer.save_position(false)?;
        let n = writer.finish(fe.crc, fe.mtime, fe.unix_mode)?;
        if let Some(e) = ctx.earlier {
            e.record(fe.index, &fe.name, n, crc)?;
        }
        ctx.progress.on_event(ProgressEvent::EntryDone {
            path: fe.name.clone(),
            bytes: n,
        });
        count += 1;
        bytes += n;
        off = end;
    }
    // The stream must end where the folder says it does, as in the usual path.
    let mut extra = [0u8; 1];
    if input.read(&mut extra).map_err(read_error)? > 0 {
        return Err(Error::Corrupt("decoded data exceeds declared size".into()));
    }
    Ok((count, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An uncompressed chunk (`reset` for control 1, else 2) holding `data`.
    fn raw(reset: bool, data: &[u8]) -> Vec<u8> {
        let mut v = vec![if reset { 1 } else { 2 }];
        v.extend_from_slice(&((data.len() - 1) as u16).to_be_bytes());
        v.extend_from_slice(data);
        v
    }

    /// An LZMA chunk header with a made-up payload: `unpack` bytes out of `pack` bytes in.
    fn lzma(control: u8, unpack: u32, pack: u16) -> Vec<u8> {
        let mut v = vec![control | ((unpack - 1) >> 16) as u8 & 0x1F];
        v.extend_from_slice(&(((unpack - 1) & 0xFFFF) as u16).to_be_bytes());
        v.extend_from_slice(&(pack - 1).to_be_bytes());
        if control >= 0xC0 {
            v.push(0x5D);
        }
        v.extend(std::iter::repeat_n(0xAA, usize::from(pack)));
        v
    }

    fn track(stream: &[u8], step: usize, c0: u64, u0: u64) -> Vec<Point> {
        let points: Points = Rc::default();
        let mut t = Lzma2Tracker::new(stream, points.clone(), c0, u0);
        let mut buf = vec![0u8; step];
        while t.read(&mut buf).unwrap() > 0 {}
        let v: Vec<Point> = points.borrow().iter().copied().collect();
        v
    }

    fn sample() -> (Vec<u8>, Vec<Point>) {
        let mut s = Vec::new();
        let mut want = Vec::new();
        // first block: a reset, then two chunks without
        want.push(Point { c: 0, u: 0 });
        s.extend(lzma(0xE0, 1000, 300));
        s.extend(lzma(0x80, 70_000, 200));
        s.extend(raw(false, b"hello"));
        // second block starts with an uncompressed reset
        want.push(Point {
            c: s.len() as u64,
            u: 1000 + 70_000 + 5,
        });
        s.extend(raw(true, b"abc"));
        s.extend(lzma(0xC0, 10, 20)); // new props but no dictionary reset: not a point
                                      // third block
        want.push(Point {
            c: s.len() as u64,
            u: 1000 + 70_000 + 5 + 3 + 10,
        });
        s.extend(lzma(0xE0, 5, 9));
        s.push(0);
        (s, want)
    }

    #[test]
    fn finds_every_dictionary_reset_however_the_bytes_arrive() {
        let (stream, want) = sample();
        for step in [1, 2, 3, 7, 64, 4096] {
            assert_eq!(track(&stream, step, 0, 0), want, "step {step}");
        }
    }

    #[test]
    fn starts_from_the_given_offsets() {
        let (stream, want) = sample();
        let shifted: Vec<Point> = want
            .iter()
            .map(|p| Point {
                c: p.c + 1000,
                u: p.u + 5000,
            })
            .collect();
        assert_eq!(track(&stream, 5, 1000, 5000), shifted);
    }

    #[test]
    fn stops_at_the_end_marker_and_at_nonsense() {
        let mut s = lzma(0xE0, 4, 4);
        s.push(0);
        s.extend(lzma(0xE0, 4, 4)); // after the end marker: not looked at
        assert_eq!(track(&s, 3, 0, 0), vec![Point { c: 0, u: 0 }]);
        let mut bad = lzma(0xE0, 4, 4);
        bad.push(0x40); // 0x03..=0x7F is no control byte
        bad.extend(lzma(0xE0, 4, 4));
        assert_eq!(track(&bad, 3, 0, 0).len(), 1);
    }

    #[test]
    fn keeps_only_the_latest_points_when_nobody_reads_them() {
        let mut s = Vec::new();
        for _ in 0..(MAX_POINTS + 10) {
            s.extend(raw(true, b"x"));
        }
        let pts = track(&s, 4096, 0, 0);
        assert_eq!(pts.len(), MAX_POINTS);
        assert_eq!(pts.last().unwrap().u, (MAX_POINTS as u64 + 9));
    }
}
