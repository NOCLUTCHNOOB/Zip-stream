//! Extraction of a decoded tar stream through the sink. Entries are consumed strictly in
//! order and never collected; `tar::Archive::unpack` is deliberately not used because it
//! would bypass every check in `zs-sink`.

use std::collections::HashMap;
use std::io::Read;
use std::time::{Duration, UNIX_EPOCH};

use tar::EntryType;
use zs_core::{Error, ProgressEvent, ProgressSink, Result};
use zs_sink::{
    sanitize_entry_path, DestRoot, Journal, JournalEntry, LimitTracker, OpenMode, RelPath,
};
use zs_zip::decode::io_to_error;
use zs_zip::resume::file_crc;

use crate::meter::Meter;

const CHUNK: usize = 64 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TarReport {
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    pub bytes_written: u64,
    pub resumed_files: u64,
    pub resumed_bytes: u64,
}

/// What an earlier run finished: `(entry index, name)` -> (size, crc).
pub type DoneMap = HashMap<(usize, String), (u64, u32)>;

pub struct TarCtx<'a> {
    pub root: &'a DestRoot,
    pub meter: &'a mut Meter,
    pub limits: &'a LimitTracker,
    pub progress: &'a dyn ProgressSink,
    pub mode: OpenMode,
    pub journal: Option<&'a Journal>,
    pub done: &'a DoneMap,
    pub verify: bool,
}

/// `.`/`./` (the root directory entry many tars start with) names nothing to create.
fn rel_for(name: &str) -> Result<Option<RelPath>> {
    let trimmed = name.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    sanitize_entry_path(trimmed).map(Some)
}

fn unix_mtime(secs: u64) -> Option<std::time::SystemTime> {
    (secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(secs))
}

/// Runs `reader` to its end through the meter, discarding the data. Used for skipped
/// entries and for the trailing part of the stream (which carries the gzip checksum).
pub fn drain<R: Read>(mut reader: R, meter: &mut Meter) -> Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let mut seen = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(io_to_error)?;
        if n == 0 {
            return Ok(());
        }
        seen += n as u64;
        meter.produced(n as u64, seen)?;
    }
}

/// Extracts every entry. Returns the stream's reader afterwards so the caller can drain
/// and thereby verify the decoder's trailer.
pub fn extract_tar<R: Read>(reader: R, ctx: &mut TarCtx<'_>) -> Result<(TarReport, R)> {
    let mut report = TarReport::default();
    let mut archive = tar::Archive::new(reader);
    {
        let entries = archive.entries().map_err(io_to_error)?;
        for (idx, entry) in entries.enumerate() {
            let mut entry = entry.map_err(io_to_error)?;
            let kind = entry.header().entry_type();
            let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
            let mode = entry.header().mode().ok();
            match kind {
                EntryType::XGlobalHeader | EntryType::XHeader => {}
                EntryType::Directory => {
                    if let Some(rel) = rel_for(&name)? {
                        ctx.root.create_dir(&rel, mode)?;
                        report.dirs += 1;
                    }
                }
                EntryType::Regular | EntryType::Continuous => {
                    let size = entry.header().size().map_err(io_to_error)?;
                    let mtime = entry.header().mtime().ok().and_then(unix_mtime);
                    let Some(rel) = rel_for(&name)? else {
                        return Err(Error::UnsafePath(format!(
                            "file entry without a name: {name}"
                        )));
                    };
                    ctx.limits.check_entry(size, size)?;
                    ctx.progress
                        .on_event(ProgressEvent::EntryStarted { path: name.clone() });

                    let finished = ctx
                        .done
                        .get(&(idx, name.clone()))
                        .filter(|(s, _)| *s == size)
                        .filter(|(_, crc)| {
                            let p = ctx.root.root().join(rel.to_path_buf());
                            std::fs::symlink_metadata(&p)
                                .is_ok_and(|m| m.is_file() && m.len() == size)
                                && (!ctx.verify || file_crc(&p) == Some(*crc))
                        })
                        .is_some();
                    if finished {
                        // Finished in an earlier run: decode through it, write nothing.
                        ctx.root.resolve_file(&rel)?;
                        drain((&mut entry).take(size), ctx.meter)?;
                        report.files += 1;
                        report.resumed_files += 1;
                        report.resumed_bytes += size;
                        continue;
                    }

                    let mut writer = ctx.root.create_file(&rel, Some(size), ctx.mode)?;
                    let mut crc = crc32fast::Hasher::new();
                    let mut buf = vec![0u8; CHUNK];
                    let mut written = 0u64;
                    loop {
                        let n = entry.read(&mut buf).map_err(io_to_error)?;
                        if n == 0 {
                            break;
                        }
                        ctx.meter.produced(n as u64, written + n as u64)?;
                        writer.write_all(&buf[..n])?;
                        crc.update(&buf[..n]);
                        written += n as u64;
                    }
                    let crc = crc.finalize();
                    let m = mode.filter(|m| m & 0o400 != 0);
                    let n = writer.finish(None, mtime, m)?;
                    if let Some(j) = ctx.journal {
                        j.append(&JournalEntry {
                            i: idx,
                            name: name.clone(),
                            size: n,
                            crc,
                        })?;
                    }
                    ctx.progress.on_event(ProgressEvent::EntryDone {
                        path: name,
                        bytes: n,
                    });
                    report.files += 1;
                    report.bytes_written += n;
                }
                EntryType::Symlink | EntryType::Link => {
                    report.skipped += 1;
                    let what = if kind == EntryType::Symlink {
                        "symlink"
                    } else {
                        "hard link"
                    };
                    ctx.progress
                        .on_event(ProgressEvent::Warning(format!("skipped {what} {name}")));
                }
                other => {
                    report.skipped += 1;
                    ctx.progress.on_event(ProgressEvent::Warning(format!(
                        "skipped {other:?} entry {name}"
                    )));
                }
            }
        }
    }
    Ok((report, archive.into_inner()))
}
