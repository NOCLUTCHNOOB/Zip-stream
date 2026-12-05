//! `Read + Seek` over a `RangeSource`, for parsing the 7z header. It must only be used from
//! a blocking thread (it calls `Handle::block_on`). One 1 MiB window is cached, so the whole
//! header parse costs a handful of requests.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

use bytes::Bytes;
use tokio::runtime::Handle;
use zs_core::{ByteRange, RangeSource};

pub const WINDOW: u64 = 1024 * 1024;

pub struct RemoteSeek {
    src: Arc<dyn RangeSource>,
    handle: Handle,
    len: u64,
    pos: u64,
    window: Option<(u64, Bytes)>,
    requests: u64,
}

impl RemoteSeek {
    pub fn new(src: Arc<dyn RangeSource>, handle: Handle) -> Self {
        let len = src.identity().total_len;
        Self {
            src,
            handle,
            len,
            pos: 0,
            window: None,
            requests: 0,
        }
    }

    /// Range requests issued so far.
    pub fn requests(&self) -> u64 {
        self.requests
    }

    fn fill(&mut self) -> io::Result<()> {
        if let Some((start, b)) = &self.window {
            if self.pos >= *start && self.pos < *start + b.len() as u64 {
                return Ok(());
            }
        }
        let end = (self.pos + WINDOW).min(self.len);
        let range = ByteRange::new(self.pos, end);
        self.requests += 1;
        let bytes = self
            .handle
            .block_on(self.src.read_range(range))
            .map_err(io::Error::other)?;
        if bytes.len() as u64 != range.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short range response",
            ));
        }
        self.window = Some((self.pos, bytes));
        Ok(())
    }
}

impl Read for RemoteSeek {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        self.fill()?;
        let Some((start, b)) = &self.window else {
            return Ok(0);
        };
        let off = (self.pos - *start) as usize;
        let n = buf.len().min(b.len() - off);
        buf[..n].copy_from_slice(&b[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for RemoteSeek {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let new = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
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

#[cfg(test)]
mod tests {
    use super::*;
    use zs_testkit::fixtures::pseudo_random;
    use zs_testkit::MemSource;

    async fn run<T: Send + 'static>(
        len: usize,
        f: impl FnOnce(&mut RemoteSeek, &[u8]) -> T + Send + 'static,
    ) -> (T, u64) {
        let data = pseudo_random(1, len);
        let src = Arc::new(MemSource::new(data.clone()));
        let handle = Handle::current();
        tokio::task::spawn_blocking(move || {
            let mut r = RemoteSeek::new(src, handle);
            let out = f(&mut r, &data);
            (out, r.requests())
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reads_and_seeks_match_the_underlying_bytes() {
        let (_, requests) = run(3_000_000, |r, data| {
            let mut buf = vec![0u8; 100];
            r.seek(SeekFrom::Start(10)).unwrap();
            r.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, &data[10..110]);
            // the cached window serves a nearby backward seek
            r.seek(SeekFrom::Start(0)).unwrap();
            r.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, &data[..100]);
            // a window boundary is crossed transparently
            r.seek(SeekFrom::Start(WINDOW - 50)).unwrap();
            let mut two = vec![0u8; 100];
            r.read_exact(&mut two).unwrap();
            assert_eq!(&two, &data[(WINDOW - 50) as usize..(WINDOW + 50) as usize]);
            // from the end, and clipped at the end
            let end = r.seek(SeekFrom::End(-10)).unwrap();
            assert_eq!(end, data.len() as u64 - 10);
            let mut rest = Vec::new();
            r.read_to_end(&mut rest).unwrap();
            assert_eq!(rest, &data[data.len() - 10..]);
            assert_eq!(r.read(&mut buf).unwrap(), 0);
            assert!(r.seek(SeekFrom::Current(-1_000_000_000)).is_err());
        })
        .await;
        assert!(requests <= 4, "{requests} requests");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn re_reading_the_cached_window_costs_nothing() {
        let (_, requests) = run(500_000, |r, _| {
            let mut buf = vec![0u8; 1000];
            for _ in 0..10 {
                r.seek(SeekFrom::Start(0)).unwrap();
                r.read_exact(&mut buf).unwrap();
            }
        })
        .await;
        assert_eq!(requests, 1);
    }
}
