//! Turning a probe outcome into one blocking `Read` over the whole object.

use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::{Buf, Bytes};
use futures::StreamExt;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Container, Error, ProgressEvent, ProgressSink, RangeSource,
    SourceIdentity,
};
use zs_net::ProbeOutcome;
use zs_reader::{ConnectionGate, OrderedRangeReader, ReaderParams, StatsHandle};
use zs_zip::decode::io_to_error;
use zs_zip::CountingSource;

/// A failure of the underlying source, kept aside because decoders only pass on the text of
/// the errors they see. `run` prefers this over whatever the decoder reported afterwards.
pub type SourceError = Arc<Mutex<Option<Error>>>;

/// Counts the bytes handed to the decoder (compressed bytes consumed), reports them as
/// progress and records source failures.
pub struct CountingReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
    err: SourceError,
    progress: Option<Arc<dyn ProgressSink>>,
    pending: u64,
}

const PROGRESS_STEP: u64 = 1 << 20;

impl<R> CountingReader<R> {
    pub fn new(
        inner: R,
        count: Arc<AtomicU64>,
        err: SourceError,
        progress: Option<Arc<dyn ProgressSink>>,
    ) -> Self {
        Self {
            inner,
            count,
            err,
            progress,
            pending: 0,
        }
    }

    fn flush_progress(&mut self) {
        if self.pending > 0 {
            if let Some(p) = &self.progress {
                p.on_event(ProgressEvent::BytesFetched(self.pending));
            }
            self.pending = 0;
        }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(0) => {
                self.flush_progress();
                Ok(0)
            }
            Ok(n) => {
                self.count.fetch_add(n as u64, Ordering::Relaxed);
                self.pending += n as u64;
                if self.pending >= PROGRESS_STEP {
                    self.flush_progress();
                }
                Ok(n)
            }
            Err(e) => {
                self.flush_progress();
                let err = io_to_error(e);
                let msg = err.to_string();
                if let Ok(mut slot) = self.err.lock() {
                    if slot.is_none() {
                        *slot = Some(err);
                    }
                }
                Err(io::Error::other(msg))
            }
        }
    }
}

/// Blocking `Read` over the single response of a server that ignored the range request:
/// first the bytes the probe already received, then the rest of the body.
pub struct StreamReader {
    cur: Bytes,
    rest: ByteStream,
    handle: Handle,
    cancel: CancellationToken,
    done: bool,
}

impl StreamReader {
    pub fn new(first: Bytes, rest: ByteStream, handle: Handle, cancel: CancellationToken) -> Self {
        Self {
            cur: first,
            rest,
            handle,
            cancel,
            done: false,
        }
    }
}

impl Read for StreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.cur.is_empty() {
            if self.done {
                return Ok(0);
            }
            let next = self.handle.block_on(async {
                tokio::select! {
                    _ = self.cancel.cancelled() => Some(Err(Error::Cancelled)),
                    item = self.rest.next() => item,
                }
            });
            match next {
                None => {
                    self.done = true;
                    return Ok(0);
                }
                Some(Ok(b)) => self.cur = b,
                Some(Err(e)) => {
                    self.done = true;
                    return Err(io::Error::other(e));
                }
            }
        }
        let n = buf.len().min(self.cur.len());
        buf[..n].copy_from_slice(&self.cur[..n]);
        self.cur.advance(n);
        Ok(n)
    }
}

/// Shared side channels of one extraction: the compressed-byte counter (for the ratio limit),
/// the slot that keeps source failures, and the progress sink.
#[derive(Clone)]
pub struct Taps {
    pub compressed: Arc<AtomicU64>,
    pub err: SourceError,
    pub progress: Option<Arc<dyn ProgressSink>>,
}

pub struct OpenedStream {
    /// With `decoded` false: the compressed bytes of the object. With `decoded` true: the
    /// already decompressed content (block-parallel decoding).
    pub reader: Box<dyn Read + Send>,
    pub decoded: bool,
    /// Messages for the user (for example why decoding is not parallel).
    pub notes: Vec<String>,
    pub container: Container,
    pub identity: SourceIdentity,
    pub stats: Option<StatsHandle>,
    pub counting: Option<Arc<CountingSource>>,
}

/// Builds the byte stream for `outcome`. Must run inside the tokio runtime; the returned
/// reader must only be read from a blocking thread.
pub async fn open_stream(
    outcome: ProbeOutcome,
    cfg: &Config,
    cancel: &CancellationToken,
    taps: Taps,
) -> OpenedStream {
    let handle = Handle::current();
    match outcome {
        ProbeOutcome::Ranged {
            source, container, ..
        } => {
            let identity = source.identity().clone();
            let counting = Arc::new(CountingSource::new(Arc::new(source)));
            let src: Arc<dyn RangeSource> = counting.clone();
            let mut notes = Vec::new();
            if matches!(container, Container::Xz | Container::Zstd) {
                match crate::parallel::choose(&*src, container, identity.total_len).await {
                    crate::parallel::Choice::Parallel(plan) => {
                        let ps = crate::parallel::open_parallel(plan, src, cfg, cancel, taps);
                        return OpenedStream {
                            reader: Box::new(ps.reader),
                            decoded: true,
                            notes,
                            container,
                            identity,
                            stats: Some(ps.stats),
                            counting: Some(counting),
                        };
                    }
                    crate::parallel::Choice::Sequential(note) => notes.extend(note),
                }
            }
            let params = ReaderParams {
                workers: cfg.connections,
                ..ReaderParams::from_config(ByteRange::new(0, identity.total_len), cfg)
            };
            let reader = OrderedRangeReader::spawn(
                src,
                params,
                ConnectionGate::new(cfg.connections),
                cancel.clone(),
            );
            let stats = reader.stats_handle();
            let blocking = reader.into_blocking_read(handle);
            OpenedStream {
                reader: Box::new(CountingReader::new(
                    blocking,
                    taps.compressed,
                    taps.err,
                    taps.progress,
                )),
                decoded: false,
                notes,
                container,
                identity,
                stats: Some(stats),
                counting: Some(counting),
            }
        }
        ProbeOutcome::NoRange {
            container,
            total_len,
            first_chunk,
            rest,
            ..
        } => OpenedStream {
            reader: Box::new(CountingReader::new(
                StreamReader::new(first_chunk, rest, handle, cancel.clone()),
                taps.compressed,
                taps.err,
                taps.progress,
            )),
            decoded: false,
            notes: Vec::new(),
            container,
            identity: SourceIdentity {
                total_len: total_len.unwrap_or(0),
                etag: None,
                last_modified: None,
                accepts_ranges: false,
            },
            stats: None,
            counting: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use zs_core::Result;

    fn stream_of(chunks: Vec<Result<Bytes>>) -> ByteStream {
        futures::stream::iter(chunks).boxed()
    }

    #[tokio::test]
    async fn stream_reader_yields_first_chunk_then_the_rest() {
        let rest = stream_of(vec![
            Ok(Bytes::from_static(b"cd")),
            Ok(Bytes::from_static(b"ef")),
        ]);
        let handle = Handle::current();
        let out = tokio::task::spawn_blocking(move || {
            let mut r = StreamReader::new(
                Bytes::from_static(b"ab"),
                rest,
                handle,
                CancellationToken::new(),
            );
            let mut v = Vec::new();
            r.read_to_end(&mut v).unwrap();
            v
        })
        .await
        .unwrap();
        assert_eq!(out, b"abcdef");
    }

    #[tokio::test]
    async fn stream_errors_and_cancellation_surface_as_our_error() {
        let handle = Handle::current();
        let (e1, e2) = tokio::task::spawn_blocking(move || {
            let rest = stream_of(vec![Err(Error::Network("reset".into()))]);
            let mut r =
                StreamReader::new(Bytes::new(), rest, handle.clone(), CancellationToken::new());
            let e1 = io_to_error(r.read(&mut [0u8; 4]).unwrap_err());
            let cancel = CancellationToken::new();
            cancel.cancel();
            let pending: ByteStream = futures::stream::pending().boxed();
            let mut r = StreamReader::new(Bytes::new(), pending, handle, cancel);
            let e2 = io_to_error(r.read(&mut [0u8; 4]).unwrap_err());
            (e1, e2)
        })
        .await
        .unwrap();
        assert!(matches!(e1, Error::Network(_)), "{e1:?}");
        assert!(matches!(e2, Error::Cancelled), "{e2:?}");
    }

    #[test]
    fn counting_reader_counts_and_keeps_the_source_error() {
        struct Failing(u8);
        impl Read for Failing {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other(Error::HttpStatus(503)));
                }
                self.0 -= 1;
                buf[0] = 7;
                Ok(1)
            }
        }
        let count = Arc::new(AtomicU64::new(0));
        let err: SourceError = Arc::default();
        let mut r = CountingReader::new(Failing(3), count.clone(), err.clone(), None);
        let mut v = Vec::new();
        assert!(r.read_to_end(&mut v).is_err());
        assert_eq!(count.load(Ordering::Relaxed), 3);
        let kept = err.lock().unwrap().take();
        assert!(matches!(kept, Some(Error::HttpStatus(503))), "{kept:?}");
    }
}
