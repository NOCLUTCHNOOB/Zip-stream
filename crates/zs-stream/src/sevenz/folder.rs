//! Decodes one 7z folder from a forward-only stream of its packed bytes and writes every
//! file in it through the sink.

use std::io::{self, Read, Seek, SeekFrom};

use sevenz_rust2::{BlockDecoder, Error as SzError, Password};
use zs_core::{Error, ProgressEvent, ProgressSink, Result};
use zs_sink::{DestRoot, OpenMode};
use zs_zip::decode::io_to_error;

use crate::earlier::Earlier;

use super::plan::{
    blame_password, map_decode_error, FileEntry, FolderPlan, Kind, DECODER_MEMORY_KB,
};

const CHUNK: usize = 64 * 1024;

/// Presents the packed stream of a folder as a `Read + Seek` over archive offsets. Seeking to
/// the current position (the decoder's first act) is free, forward seeks read and discard,
/// and any backward seek is an error: the stream cannot go back.
pub struct ForwardSeek<R> {
    inner: R,
    pos: u64,
}

impl<R: Read> ForwardSeek<R> {
    pub fn new(inner: R, start: u64) -> Self {
        Self { inner, pos: start }
    }
}

impl<R: Read> Read for ForwardSeek<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read> Seek for ForwardSeek<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(d) => self.pos.checked_add_signed(d).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "seek before the start")
            })?,
            SeekFrom::End(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "cannot seek from the end of a stream",
                ))
            }
        };
        if target < self.pos {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "backward seek in a forward-only 7z folder stream",
            ));
        }
        let skip = target - self.pos;
        if skip > 0 {
            let n = io::copy(&mut (&mut self.inner).take(skip), &mut io::sink())?;
            self.pos += n;
            if n != skip {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(self.pos)
    }
}

/// A folder held in memory, addressed by archive offsets (for folders whose decoder jumps
/// between several pack streams).
pub struct Buffered {
    data: Vec<u8>,
    base: u64,
    pos: u64,
}

impl Buffered {
    pub fn new(data: Vec<u8>, base: u64) -> Self {
        Self {
            data,
            base,
            pos: base,
        }
    }
}

impl Read for Buffered {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(off) = self.pos.checked_sub(self.base) else {
            return Ok(0);
        };
        let off = off as usize;
        if off >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.data.len() - off);
        buf[..n].copy_from_slice(&self.data[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Buffered {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let end = self.base + self.data.len() as u64;
        let new = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => end.checked_add_signed(d),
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

pub struct FolderCtx<'a> {
    pub root: &'a DestRoot,
    pub progress: &'a dyn ProgressSink,
    pub mode: OpenMode,
    pub archive: &'a sevenz_rust2::Archive,
    /// Journal of this run. `None` when nothing is recorded.
    pub earlier: Option<&'a Earlier>,
    /// Entries (by archive index) an earlier run finished: decoded through, never rewritten.
    pub finished: &'a std::collections::HashSet<usize>,
    /// For encrypted folders.
    pub password: &'a Password,
    /// Set for a folder that can be continued after a restart (see `resume`).
    pub resume: Option<super::resume::ResumeCtx<'a>>,
}

/// A read error from the decoder stack: its own checksum failures become `Corrupt`.
pub(super) fn read_error(e: io::Error) -> Error {
    let sz = e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<SzError>());
    match sz {
        Some(SzError::ChecksumVerificationFailed) => Error::Corrupt("7z checksum mismatch".into()),
        _ => io_to_error(e),
    }
}

/// Copies `src` into `writer`; returns the byte count and the CRC32 of what was copied.
fn pump(src: &mut dyn Read, writer: &mut zs_sink::EntryWriter) -> Result<(u64, u32)> {
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    let mut crc = crc32fast::Hasher::new();
    loop {
        let n = src.read(&mut buf).map_err(read_error)?;
        if n == 0 {
            return Ok((total, crc.finalize()));
        }
        writer.write_all(&buf[..n])?;
        crc.update(&buf[..n]);
        total += n as u64;
    }
}

fn write_entry(fe: &FileEntry, reader: &mut dyn Read, ctx: &FolderCtx<'_>) -> Result<u64> {
    ctx.progress.on_event(ProgressEvent::EntryStarted {
        path: fe.name.clone(),
    });
    if fe.kind == Kind::Symlink {
        // Its bytes are part of the folder stream and must be consumed, never written.
        io::copy(reader, &mut io::sink()).map_err(read_error)?;
        return Ok(0);
    }
    if ctx.finished.contains(&fe.index) {
        // Finished in an earlier run. Its bytes are part of a solid stream and must be
        // decoded to reach the next file, but nothing is written; the decoder still checks
        // them against the archive's CRC.
        ctx.root.resolve_file(&fe.rel)?;
        io::copy(reader, &mut io::sink()).map_err(read_error)?;
        return Ok(0);
    }
    let mut writer = ctx.root.create_file(&fe.rel, Some(fe.size), ctx.mode)?;
    let (_, crc) = pump(reader, &mut writer)?;
    let n = writer.finish(fe.crc, fe.mtime, fe.unix_mode)?;
    if let Some(e) = ctx.earlier {
        e.record(fe.index, &fe.name, n, crc)?;
    }
    ctx.progress.on_event(ProgressEvent::EntryDone {
        path: fe.name.clone(),
        bytes: n,
    });
    Ok(n)
}

/// Decodes `folder` from `source` (positioned at `folder.pack_range.start`). Returns
/// (files written, bytes written). A failing file removes its own partial output.
pub fn run_folder<R: Read + Seek>(
    folder: &FolderPlan,
    source: &mut R,
    ctx: &FolderCtx<'_>,
) -> Result<(u64, u64)> {
    let decoder = BlockDecoder::new_with_memory_limit(
        1,
        DECODER_MEMORY_KB,
        folder.index,
        ctx.archive,
        ctx.password,
        source,
    );
    let mut files = folder.files.iter();
    let (mut count, mut bytes) = (0u64, 0u64);
    let mut key_proven = false;
    let mut failure: Option<Error> = None;
    let res = decoder.for_each_entries(&mut |entry, reader| {
        let Some(fe) = files.next() else {
            failure = Some(Error::Corrupt(format!(
                "{}: the folder holds more entries than its header lists",
                entry.name
            )));
            return Err(SzError::Other("unplanned entry".into()));
        };
        if entry.name != fe.name || entry.size != fe.size {
            failure = Some(Error::Corrupt(format!(
                "{}: entry order or size differs from the plan",
                fe.name
            )));
            return Err(SzError::Other("plan mismatch".into()));
        }
        match write_entry(fe, reader, ctx) {
            Ok(n) => {
                if fe.kind == Kind::File && !ctx.finished.contains(&fe.index) {
                    count += 1;
                    bytes += n;
                    // A file whose CRC matched proves the key was right.
                    if fe.crc.is_some() && n > 0 {
                        key_proven = true;
                    }
                }
                Ok(true)
            }
            Err(e) => {
                failure = Some(e);
                Err(SzError::Other("entry failed".into()))
            }
        }
    });
    // Once a file of this folder came out with the right CRC the password is right, so a
    // later failure is damage, not a wrong password.
    let blame = folder.encrypted && !key_proven;
    if let Some(e) = failure {
        return Err(blame_password(e, blame));
    }
    res.map_err(|e| map_decode_error(e, blame))?;
    Ok((count, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn forward_seek_allows_the_free_seek_and_forward_skips_only() {
        let data: Vec<u8> = (0..100u8).collect();
        let mut s = ForwardSeek::new(Cursor::new(data), 1000);
        assert_eq!(s.seek(SeekFrom::Start(1000)).unwrap(), 1000);
        let mut b = [0u8; 4];
        s.read_exact(&mut b).unwrap();
        assert_eq!(b, [0, 1, 2, 3]);
        assert_eq!(s.seek(SeekFrom::Start(1010)).unwrap(), 1010);
        s.read_exact(&mut b).unwrap();
        assert_eq!(b, [10, 11, 12, 13]);
        assert!(s.seek(SeekFrom::Start(1000)).is_err(), "backward seek");
        assert!(s.seek(SeekFrom::End(0)).is_err());
        assert!(s.seek(SeekFrom::Start(5000)).is_err(), "past the end");
    }

    #[test]
    fn buffered_addresses_by_archive_offset() {
        let mut b = Buffered::new(vec![1, 2, 3, 4, 5, 6], 500);
        b.seek(SeekFrom::Start(503)).unwrap();
        let mut x = [0u8; 2];
        b.read_exact(&mut x).unwrap();
        assert_eq!(x, [4, 5]);
        b.seek(SeekFrom::Start(500)).unwrap();
        b.read_exact(&mut x).unwrap();
        assert_eq!(x, [1, 2]);
        b.seek(SeekFrom::Start(600)).unwrap();
        assert_eq!(b.read(&mut x).unwrap(), 0);
    }
}
