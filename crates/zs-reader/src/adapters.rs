//! Stream and blocking `Read` views of an `OrderedRangeReader`.

use std::io;

use bytes::Bytes;
use futures::Stream;
use tokio::runtime::Handle;
use zs_core::Result;

use crate::driver::OrderedRangeReader;

impl OrderedRangeReader {
    /// Blocks as an async stream. Dropping the stream cancels the reader.
    pub fn into_stream(self) -> impl Stream<Item = Result<Bytes>> {
        futures::stream::unfold(self, |mut r| async move {
            match r.next_block().await {
                Ok(Some(b)) => Some((Ok(b), r)),
                Ok(None) => None,
                Err(e) => Some((Err(e), r)),
            }
        })
    }

    /// A blocking `std::io::Read`. **Only call `read` from `spawn_blocking` or a plain
    /// thread**, never from async code (`Handle::block_on` would panic there). Errors are
    /// wrapped in `io::Error::other`; the original `zs_core::Error` is its inner value.
    pub fn into_blocking_read(self, handle: Handle) -> BlockingReader {
        BlockingReader {
            reader: self,
            handle,
            cur: Bytes::new(),
        }
    }
}

pub struct BlockingReader {
    reader: OrderedRangeReader,
    handle: Handle,
    cur: Bytes,
}

impl io::Read for BlockingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.cur.is_empty() {
            match self.handle.block_on(self.reader.next_block()) {
                Ok(Some(b)) => self.cur = b,
                Ok(None) => return Ok(0),
                Err(e) => return Err(io::Error::other(e)),
            }
        }
        let n = buf.len().min(self.cur.len());
        buf[..n].copy_from_slice(&self.cur[..n]);
        bytes::Buf::advance(&mut self.cur, n);
        Ok(n)
    }
}
