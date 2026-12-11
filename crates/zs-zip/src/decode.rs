//! Synchronous, network-free decoding of one entry into an `EntryWriter`.

use std::io::{self, Read};

use flate2::read::DeflateDecoder;
use zs_core::{Error, Password, Result};
use zs_sink::{dos_to_system_time, EntryWriter};

use crate::crypt::{payload_len, Decrypted, Encryption, ZipCryptoCheck};
use crate::local::read_local_header;
use crate::plan::{Method, ZipEntryPlan};

const CHUNK: usize = 64 * 1024;

/// Converts an `io::Error` back into our error type. Errors that carry a `zs_core::Error`
/// (from the blocking reader) are unwrapped; decoder and truncation errors become `Corrupt`.
pub fn io_to_error(e: io::Error) -> Error {
    let kind = e.kind();
    let text = e.to_string();
    if e.get_ref().is_some_and(|inner| inner.is::<Error>()) {
        if let Some(inner) = e.into_inner() {
            if let Ok(err) = inner.downcast::<Error>() {
                return *err;
            }
        }
        return Error::Io(io::Error::new(kind, text));
    }
    match kind {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
            Error::Corrupt(text)
        }
        _ => Error::Io(e),
    }
}

/// Copies `src` into the writer in 64 KiB chunks and returns the bytes copied.
fn pump<R: Read>(mut src: R, writer: &mut EntryWriter) -> Result<u64> {
    let mut buf = vec![0u8; CHUNK];
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf).map_err(io_to_error)?;
        if n == 0 {
            return Ok(total);
        }
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// Decodes one entry from `stream`, which must start at the entry's local header and end at
/// (or after) the end of its span. Whatever remains of the stream after the compressed data
/// (a data descriptor, say) is drained so a shared stream stays aligned. On any error the
/// writer is dropped, which removes the partial file.
pub fn run_entry<R: Read>(
    mut stream: R,
    entry: &ZipEntryPlan,
    mut writer: EntryWriter,
    password: Option<&Password>,
) -> Result<u64> {
    read_local_header(&mut stream, entry.name.as_bytes())?;
    {
        let raw = (&mut stream).take(entry.compressed_size);
        let check = ZipCryptoCheck::new(entry.crc32, entry.dos_time.1, entry.flags);
        let mut data = Decrypted::open(
            raw,
            entry.encryption,
            entry.compressed_size,
            check,
            password,
        )?;
        let decoded = decode_data(&mut data, entry, &mut writer);
        match decoded {
            Ok(()) => data.finish()?,
            // Garbage from a wrong password that slipped past the quick check (1 in 256 for
            // ZipCrypto) looks like damaged data; say both.
            Err(Error::Corrupt(m)) if entry.encryption == Encryption::ZipCrypto => {
                return Err(Error::Corrupt(format!(
                    "{m} (the data is damaged or the password is wrong)"
                )));
            }
            Err(e) => return Err(e),
        }
    }
    io::copy(&mut stream, &mut io::sink()).map_err(io_to_error)?;
    let mtime = dos_to_system_time(entry.dos_time.0, entry.dos_time.1);
    // Never apply a mode that would make the file unreadable for its owner.
    let mode = entry.unix_mode.filter(|m| m & 0o400 != 0);
    // AE-2 stores no CRC; its authentication code was checked above.
    let crc = entry.encryption.has_crc().then_some(entry.crc32);
    writer.finish(crc, mtime, mode)
}

fn decode_data<R: Read>(
    data: &mut R,
    entry: &ZipEntryPlan,
    writer: &mut EntryWriter,
) -> Result<()> {
    match entry.method {
        Method::Stored => {
            let n = pump(&mut *data, writer)?;
            if n != payload_len(entry.compressed_size, entry.encryption) {
                return Err(Error::Corrupt(format!(
                    "{}: truncated stored data",
                    entry.name
                )));
            }
        }
        Method::Deflate => {
            pump(DeflateDecoder::new(&mut *data), writer)?;
        }
        Method::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(&mut *data).map_err(io_to_error)?;
            pump(decoder, writer)?;
        }
        Method::Other(m) => return Err(Error::Unsupported(format!("zip method {m}"))),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::plan_zip;
    use std::io::Cursor;
    use zs_core::Config;
    use zs_sink::{DestRoot, OpenMode, SinkOptions};
    use zs_testkit::fixtures::{compressible, pseudo_random, zip_deflate, zip_stored, zip_zstd};
    use zs_testkit::MemSource;

    struct Fx {
        _dir: tempfile::TempDir,
        root: DestRoot,
        zip: Vec<u8>,
        entries: Vec<ZipEntryPlan>,
    }

    async fn fx(zip: Vec<u8>) -> Fx {
        let plan = plan_zip(&MemSource::new(zip.clone()), &Config::default())
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = DestRoot::new(&dir.path().join("out"), SinkOptions::default()).unwrap();
        Fx {
            _dir: dir,
            root,
            zip,
            entries: plan.entries,
        }
    }

    impl Fx {
        fn run(&self, e: &ZipEntryPlan, span_bytes: &[u8]) -> Result<u64> {
            let rel = zs_sink::sanitize_entry_path(&e.name).unwrap();
            let w = self
                .root
                .create_file(&rel, Some(e.uncompressed_size), OpenMode::CreateNew)?;
            run_entry(Cursor::new(span_bytes.to_vec()), e, w, None)
        }
        fn span(&self, e: &ZipEntryPlan) -> Vec<u8> {
            self.zip[e.span.start as usize..e.span.end as usize].to_vec()
        }
        fn file(&self, name: &str) -> std::path::PathBuf {
            self.root.root().join(name)
        }
    }

    fn sample() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("text.txt", compressible(1, 30_000)),
            ("rand.bin", pseudo_random(2, 4_000)),
            ("empty", vec![]),
        ]
    }

    #[tokio::test]
    async fn deflate_and_stored_round_trip() {
        for zip in [zip_deflate(&sample()), zip_stored(&sample())] {
            let f = fx(zip).await;
            for (e, (name, data)) in f.entries.iter().zip(sample().iter()) {
                // entries are in offset order = insertion order
                assert_eq!(&e.name, name);
                assert_eq!(f.run(e, &f.span(e)).unwrap(), data.len() as u64);
                assert_eq!(&std::fs::read(f.file(name)).unwrap(), data);
            }
        }
    }

    #[tokio::test]
    async fn zstd_method_93_round_trips_and_detects_damage() {
        let f = fx(zip_zstd(&sample())).await;
        assert!(f
            .entries
            .iter()
            .all(|e| e.method == Method::Zstd || e.uncompressed_size == 0));
        for (e, (name, data)) in f.entries.iter().zip(sample().iter()) {
            assert_eq!(f.run(e, &f.span(e)).unwrap(), data.len() as u64);
            assert_eq!(&std::fs::read(f.file(name)).unwrap(), data);
        }
        let f = fx(zip_zstd(&sample())).await;
        let e = &f.entries[1]; // incompressible data: a flipped byte must not slip through
        let mut span = f.span(e);
        let mid = 30 + e.name.len() + e.compressed_size as usize / 2;
        span[mid] ^= 0xFF;
        let r = f.run(e, &span);
        assert!(
            matches!(r, Err(Error::Corrupt(_)) | Err(Error::CrcMismatch { .. })),
            "{r:?}"
        );
        assert!(!f.file("rand.bin").exists());
    }

    #[tokio::test]
    async fn trailing_bytes_in_the_span_are_drained() {
        let f = fx(zip_deflate(&sample())).await;
        let e = &f.entries[0];
        let mut span = f.span(e);
        span.extend([0xEEu8; 16]); // pretend a data descriptor follows
        assert!(f.run(e, &span).is_ok());
    }

    #[tokio::test]
    async fn corrupted_compressed_byte_is_an_error_and_removes_the_file() {
        let f = fx(zip_deflate(&sample())).await;
        let e = &f.entries[0];
        let mut span = f.span(e);
        let mid = 30 + e.name.len() + e.compressed_size as usize / 2;
        span[mid] ^= 0xFF;
        let r = f.run(e, &span);
        assert!(
            matches!(r, Err(Error::Corrupt(_)) | Err(Error::CrcMismatch { .. })),
            "{r:?}"
        );
        assert!(!f.file("text.txt").exists());
    }

    #[tokio::test]
    async fn wrong_crc_is_reported_and_removes_the_file() {
        let f = fx(zip_stored(&sample())).await;
        let mut e = f.entries[1].clone();
        e.crc32 ^= 1;
        let r = f.run(&e, &f.span(&e));
        assert!(matches!(r, Err(Error::CrcMismatch { .. })), "{r:?}");
        assert!(!f.file("rand.bin").exists());
    }

    #[tokio::test]
    async fn truncated_stream_is_corrupt() {
        for zip in [zip_deflate(&sample()), zip_stored(&sample())] {
            let f = fx(zip).await;
            let e = &f.entries[0];
            let span = f.span(e);
            let r = f.run(e, &span[..span.len() / 2]);
            assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
            assert!(!f.file("text.txt").exists());
        }
    }

    #[tokio::test]
    async fn declared_size_smaller_than_real_is_a_limit_error() {
        for zip in [zip_deflate(&sample()), zip_stored(&sample())] {
            let f = fx(zip).await;
            let mut e = f.entries[0].clone();
            e.uncompressed_size -= 1;
            if e.method == Method::Stored {
                e.compressed_size -= 1; // keep the entry self-consistent; data is shorter than span
            }
            let r = f.run(&e, &f.span(&e));
            assert!(
                matches!(
                    r,
                    Err(Error::LimitExceeded(_) | Error::Corrupt(_) | Error::CrcMismatch { .. })
                ),
                "{r:?}"
            );
            assert!(!f.file("text.txt").exists());
        }
    }

    #[tokio::test]
    async fn empty_entry_round_trips() {
        let f = fx(zip_deflate(&sample())).await;
        let e = f.entries.iter().find(|e| e.name == "empty").unwrap();
        assert_eq!(f.run(e, &f.span(e)).unwrap(), 0);
        assert!(std::fs::read(f.file("empty")).unwrap().is_empty());
    }

    #[tokio::test]
    async fn unsupported_method_is_reported() {
        let f = fx(zip_deflate(&sample())).await;
        let mut e = f.entries[0].clone();
        e.method = Method::Other(14);
        assert!(matches!(f.run(&e, &f.span(&e)), Err(Error::Unsupported(_))));
        assert!(!f.file("text.txt").exists());
    }

    #[test]
    fn io_errors_wrapping_core_errors_are_unwrapped() {
        let e = io_to_error(io::Error::other(Error::Cancelled));
        assert!(matches!(e, Error::Cancelled));
        let e = io_to_error(io::Error::other(Error::HttpStatus(503)));
        assert!(matches!(e, Error::HttpStatus(503)));
        assert!(matches!(
            io_to_error(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Error::Corrupt(_)
        ));
        assert!(matches!(
            io_to_error(io::Error::from(io::ErrorKind::PermissionDenied)),
            Error::Io(_)
        ));
    }
}
