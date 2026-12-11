//! Best-effort zip extraction from one forward-only stream, for servers that ignore Range.
//!
//! Entries are read in archive order from their local headers, so only archives that were
//! written with sizes in their local headers work. Entries whose sizes live in a trailing data
//! descriptor (what `zip -` and many streaming producers write) are reported as unsupported,
//! because the zip crate's stream reader needs the sizes up front.
//! There is no resume and symlinks arrive as plain files (the stream carries no mode).

use std::io::Read;

use zip::result::ZipError;
use zs_core::{Error, ProgressEvent, ProgressSink, Result};
use zs_sink::{sanitize_entry_path, DestRoot, LimitTracker, OpenMode};
use zs_zip::decode::io_to_error;

use crate::meter::Meter;

const CHUNK: usize = 64 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ZipStreamReport {
    pub files: u64,
    pub dirs: u64,
    pub bytes_written: u64,
}

fn map_zip_error(e: ZipError) -> Error {
    match e {
        ZipError::Io(e) => io_to_error(e),
        ZipError::UnsupportedArchive(m) if m.to_lowercase().contains("password") => {
            Error::Unsupported(
                "this zip is protected, and the server doesn't allow reading it in parts; \
                 download it first, then extract the saved file with the password"
                    .into(),
            )
        }
        ZipError::UnsupportedArchive(m) => {
            Error::Unsupported(format!("zip cannot be streamed: {m}"))
        }
        ZipError::CompressionMethodNotSupported(m) => Error::Unsupported(format!("zip method {m}")),
        other => Error::Corrupt(other.to_string()),
    }
}

pub fn extract_zip_stream<R: Read>(
    mut reader: R,
    root: &DestRoot,
    meter: &mut Meter,
    limits: &LimitTracker,
    progress: &dyn ProgressSink,
    mode: OpenMode,
) -> Result<ZipStreamReport> {
    let mut report = ZipStreamReport::default();
    let mut buf = vec![0u8; CHUNK];
    while let Some(mut file) =
        zip::read::read_zipfile_from_stream(&mut reader).map_err(map_zip_error)?
    {
        let name = String::from_utf8_lossy(file.name_raw()).into_owned();
        let rel = sanitize_entry_path(&name)?;
        if file.is_dir() {
            root.create_dir(&rel, None)?;
            report.dirs += 1;
            continue;
        }
        // Sizes in the local header are zero when a data descriptor follows; real limits
        // are enforced on the bytes actually produced.
        limits.check_entry(file.size(), file.compressed_size())?;
        progress.on_event(ProgressEvent::EntryStarted { path: name.clone() });
        let mut writer = root.create_file(&rel, None, mode)?;
        let mut written = 0u64;
        loop {
            let n = file.read(&mut buf).map_err(io_to_error)?;
            if n == 0 {
                break;
            }
            meter.produced(n as u64, written + n as u64)?;
            writer.write_all(&buf[..n])?;
            written += n as u64;
        }
        // The decompressing reader has already verified the CRC32 at end of data.
        let n = writer.finish(None, None, None)?;
        progress.on_event(ProgressEvent::EntryDone {
            path: name,
            bytes: n,
        });
        report.files += 1;
        report.bytes_written += n;
    }
    Ok(report)
}
