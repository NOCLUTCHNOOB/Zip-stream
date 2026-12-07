//! Archives that are already on this computer.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use futures::StreamExt;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use zs_core::{
    sniff, ByteRange, ByteStream, Container, Error, RangeSource, Result, SourceIdentity,
};

const SNIFF_BYTES: u64 = 1024;
const STREAM_CHUNK: usize = 1 << 20;

/// An opened local file and what it was found to be.
pub(crate) struct LocalArchive {
    pub path: PathBuf,
    pub container: Container,
    pub source: Arc<FileSource>,
}

struct Read1 {
    range: ByteRange,
    reply: oneshot::Sender<io::Result<Bytes>>,
}

/// Random access to a file, so the zip and 7z extractors work on it as they do on a server
/// with ranges.
///
/// Reads run on one thread of their own. They must not use the runtime's blocking pool: the
/// decoders occupy that pool while they wait for these reads, so a small pool would deadlock.
/// One thread also keeps disk access orderly; decompression is what runs in parallel.
pub(crate) struct FileSource {
    identity: SourceIdentity,
    reads: mpsc::Sender<Read1>,
    cancel: CancellationToken,
}

impl FileSource {
    fn new(file: File, identity: SourceIdentity, cancel: CancellationToken) -> Result<Self> {
        let (reads, queue) = mpsc::channel::<Read1>();
        // Ends when the source (and with it the sender) is dropped.
        std::thread::Builder::new()
            .name("zs-file-reader".into())
            .spawn(move || {
                for Read1 { range, reply } in queue {
                    if reply.is_closed() {
                        continue;
                    }
                    let mut buf = vec![0u8; range.len() as usize];
                    let r = zs_raw::positional::read_exact_at(&file, &mut buf, range.start);
                    let _ = reply.send(r.map(|()| Bytes::from(buf)));
                }
            })?;
        Ok(Self {
            identity,
            reads,
            cancel,
        })
    }

    /// A string that changes when the file is replaced or edited.
    pub(crate) fn version(&self) -> Option<String> {
        self.identity.etag.clone()
    }
}

#[async_trait::async_trait]
impl RangeSource for FileSource {
    fn identity(&self) -> &SourceIdentity {
        &self.identity
    }

    async fn read_range(&self, range: ByteRange) -> Result<Bytes> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if range.start > range.end || range.end > self.identity.total_len {
            return Err(Error::Corrupt("the archive points past its own end".into()));
        }
        let (reply, answer) = oneshot::channel();
        let gone = || Error::Io(io::Error::other("the file reader stopped"));
        self.reads
            .send(Read1 { range, reply })
            .map_err(|_| gone())?;
        tokio::select! {
            _ = self.cancel.cancelled() => Err(Error::Cancelled),
            r = answer => Ok(r.map_err(|_| gone())??),
        }
    }

    async fn read_suffix(&self, n: u64) -> Result<Bytes> {
        let len = self.identity.total_len;
        self.read_range(ByteRange::new(len - n.min(len), len)).await
    }

    async fn open_full_stream(&self) -> Result<ByteStream> {
        // Not used: streamed formats read the file through `stream`.
        Err(Error::Unsupported("not a network source".into()))
    }
}

/// The whole file as a stream. It reads synchronously, which is right for its only consumer:
/// a decoder that polls it from a blocking thread.
pub(crate) fn stream(path: &Path) -> Result<ByteStream> {
    let mut file = File::open(path)?;
    let chunks = std::iter::from_fn(move || {
        let mut buf = vec![0u8; STREAM_CHUNK];
        match file.read(&mut buf) {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some(Ok(Bytes::from(buf)))
            }
            Err(e) => Some(Err(Error::Io(e))),
        }
    });
    Ok(futures::stream::iter(chunks).boxed())
}

pub(crate) fn open_local(path: &Path, cancel: CancellationToken) -> Result<LocalArchive> {
    // Checked before opening: opening a pipe would block.
    if !std::fs::metadata(path)?.is_file() {
        return Err(Error::Unsupported(format!(
            "{} is not a file",
            path.display()
        )));
    }
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    let total_len = meta.len();
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().to_string());
    let mut head = Vec::new();
    (&mut file).take(SNIFF_BYTES).read_to_end(&mut head)?;
    let identity = SourceIdentity {
        total_len,
        etag: Some(format!(
            "file:{total_len}:{}",
            modified.as_deref().unwrap_or("-")
        )),
        last_modified: modified,
        accepts_ranges: true,
    };
    Ok(LocalArchive {
        path: path.to_path_buf(),
        container: sniff(&head),
        source: Arc::new(FileSource::new(file, identity, cancel)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_with(data: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, data).unwrap();
        (dir, path)
    }

    #[tokio::test]
    async fn reads_ranges_and_refuses_to_pass_the_end() {
        let (_d, path) = file_with(b"0123456789");
        let a = open_local(&path, CancellationToken::new()).unwrap();
        let s = &a.source;
        assert_eq!(
            &s.read_range(ByteRange::new(2, 5)).await.unwrap()[..],
            b"234"
        );
        assert_eq!(&s.read_suffix(3).await.unwrap()[..], b"789");
        assert_eq!(s.read_suffix(99).await.unwrap().len(), 10);
        assert!(matches!(
            s.read_range(ByteRange::new(5, 11)).await,
            Err(Error::Corrupt(_))
        ));
    }

    #[tokio::test]
    async fn a_file_that_shrinks_gives_an_error_and_cancel_is_honoured() {
        let (_d, path) = file_with(&[1u8; 100]);
        let cancel = CancellationToken::new();
        let a = open_local(&path, cancel.clone()).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(10)
            .unwrap();
        assert!(matches!(
            a.source.read_range(ByteRange::new(0, 100)).await,
            Err(Error::Io(_))
        ));
        cancel.cancel();
        assert!(matches!(
            a.source.read_range(ByteRange::new(0, 5)).await,
            Err(Error::Cancelled)
        ));
    }
}
