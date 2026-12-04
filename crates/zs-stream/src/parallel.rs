//! Block-parallel decoding of xz files with several blocks and of seekable zstd files.
//!
//! The block table (xz index / zstd seekable table) is read from the end of the file first.
//! If it describes at least two independent blocks of bounded size, the blocks are fetched in
//! order through one `OrderedRangeReader`, decoded on several threads by an `OrderedMap`, and
//! handed on as one continuous `Read`. Memory is bounded by the reader's window plus
//! `2 * decode_threads` blocks (compressed + decoded, each capped at 64 MiB).
//! Anything else decodes sequentially.

use std::io::{self, Read};
use std::sync::Arc;

use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use zs_core::{ByteRange, Config, Container, Error, RangeSource, Result};
use zs_reader::{ConnectionGate, OrderedMap, OrderedRangeReader, ReaderParams, StatsHandle};
use zs_zip::decode::io_to_error;

use crate::source::{CountingReader, Taps};
use crate::xz::{self, XzBlock, XzLayout};
use crate::zstd_seekable::{self, ZstdFrame};

const TAIL_GUESS: u64 = 64 * 1024;

pub const SINGLE_BLOCK_WARNING: &str = "single-block xz: decode speed limited to one core";

pub enum ParallelPlan {
    Xz(XzLayout),
    Zstd(Vec<ZstdFrame>),
}

impl ParallelPlan {
    pub fn block_count(&self) -> usize {
        match self {
            ParallelPlan::Xz(l) => l.blocks.len(),
            ParallelPlan::Zstd(f) => f.len(),
        }
    }
}

pub enum Choice {
    Parallel(ParallelPlan),
    /// Decode sequentially; the string, when present, is a warning for the user.
    Sequential(Option<String>),
}

async fn tail(src: &dyn RangeSource, total: u64, want: u64) -> Result<bytes::Bytes> {
    src.read_suffix(want.min(total)).await
}

/// Reads the block table and decides. Never fails: any problem means "sequential".
pub async fn choose(src: &dyn RangeSource, container: Container, total_len: u64) -> Choice {
    match container {
        Container::Xz => choose_xz(src, total_len).await.unwrap_or_else(|e| {
            Choice::Sequential(Some(format!("xz: {e}; decoding sequentially")))
        }),
        Container::Zstd => choose_zstd(src, total_len).await.unwrap_or_else(|e| {
            Choice::Sequential(Some(format!("zstd: {e}; decoding sequentially")))
        }),
        _ => Choice::Sequential(None),
    }
}

async fn choose_xz(src: &dyn RangeSource, total: u64) -> Result<Choice> {
    if total < xz::HEADER_LEN + xz::FOOTER_LEN {
        return Ok(Choice::Sequential(None));
    }
    let mut t = tail(src, total, TAIL_GUESS).await?;
    let need = xz::tail_len_needed(&t)?;
    if need > t.len() as u64 {
        t = tail(src, total, need).await?;
    }
    let head = src.read_range(ByteRange::new(0, xz::HEADER_LEN)).await?;
    let header: [u8; 12] = head[..]
        .try_into()
        .map_err(|_| Error::Corrupt("xz header cut short".into()))?;
    let layout = xz::parse_layout(&t, total, &header)?;
    if layout.blocks.len() < 2 {
        return Ok(Choice::Sequential(Some(SINGLE_BLOCK_WARNING.into())));
    }
    if layout
        .blocks
        .iter()
        .any(|b| b.uncompressed_len > xz::MAX_BLOCK || b.compressed_len > xz::MAX_BLOCK)
    {
        return Ok(Choice::Sequential(Some(
            "xz blocks over 64 MiB: decoding sequentially".into(),
        )));
    }
    Ok(Choice::Parallel(ParallelPlan::Xz(layout)))
}

async fn choose_zstd(src: &dyn RangeSource, total: u64) -> Result<Choice> {
    if total < zstd_seekable::FOOTER_LEN {
        return Ok(Choice::Sequential(None));
    }
    let mut t = tail(src, total, TAIL_GUESS).await?;
    // Not in the seekable format: the common case, no warning.
    let Ok(need) = zstd_seekable::tail_len_needed(&t) else {
        return Ok(Choice::Sequential(None));
    };
    if need > t.len() as u64 {
        t = tail(src, total, need).await?;
    }
    let frames = zstd_seekable::parse_table(&t, total)?;
    if frames.len() < 2 {
        return Ok(Choice::Sequential(None));
    }
    if frames.iter().any(|f| {
        f.decompressed_len > zstd_seekable::MAX_FRAME || f.compressed_len > zstd_seekable::MAX_FRAME
    }) {
        return Ok(Choice::Sequential(Some(
            "zstd frames over 64 MiB: decoding sequentially".into(),
        )));
    }
    Ok(Choice::Parallel(ParallelPlan::Zstd(frames)))
}

#[derive(Clone, Copy)]
enum Job {
    Xz(XzBlock),
    Zstd(ZstdFrame),
}

/// Pulls the next compressed block from the ordered reader.
struct Feeder {
    reader: CountingReader<zs_reader::BlockingReader>,
    items: std::vec::IntoIter<(u64, Job)>,
    done: bool,
}

impl Iterator for Feeder {
    type Item = Result<(Job, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let (len, job) = self.items.next()?;
        let mut buf = vec![0u8; len as usize];
        match self.reader.read_exact(&mut buf) {
            Ok(()) => Some(Ok((job, buf))),
            Err(e) => {
                self.done = true;
                Some(Err(io_to_error(e)))
            }
        }
    }
}

/// The decoded blocks as one continuous stream.
pub struct ConcatReader {
    map: OrderedMap<Vec<u8>>,
    cur: Vec<u8>,
    pos: usize,
}

impl Read for ConcatReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.pos >= self.cur.len() {
            match self.map.next() {
                Ok(Some(v)) => {
                    self.cur = v;
                    self.pos = 0;
                }
                Ok(None) => return Ok(0),
                Err(e) => return Err(io::Error::other(e)),
            }
        }
        let n = buf.len().min(self.cur.len() - self.pos);
        buf[..n].copy_from_slice(&self.cur[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

pub struct ParallelStream {
    pub reader: ConcatReader,
    pub stats: StatsHandle,
}

/// Starts fetching and decoding. Must run inside the tokio runtime; the returned reader must
/// only be read from a blocking thread.
pub fn open_parallel(
    plan: ParallelPlan,
    source: Arc<dyn RangeSource>,
    cfg: &Config,
    cancel: &CancellationToken,
    taps: Taps,
) -> ParallelStream {
    let (region, items, header): (ByteRange, Vec<(u64, Job)>, Option<[u8; 12]>) = match &plan {
        ParallelPlan::Xz(l) => (
            ByteRange::new(xz::HEADER_LEN, l.blocks_end),
            l.blocks
                .iter()
                .map(|b| (b.compressed_len, Job::Xz(*b)))
                .collect(),
            Some(l.header),
        ),
        ParallelPlan::Zstd(frames) => {
            let end = frames.last().map_or(0, |f| f.offset + f.compressed_len);
            (
                ByteRange::new(0, end),
                frames
                    .iter()
                    .map(|f| (f.compressed_len, Job::Zstd(*f)))
                    .collect(),
                None,
            )
        }
    };
    let params = ReaderParams {
        workers: cfg.connections,
        ..ReaderParams::from_config(region, cfg)
    };
    let reader = OrderedRangeReader::spawn(
        source,
        params,
        ConnectionGate::new(cfg.connections),
        cancel.clone(),
    );
    let stats = reader.stats_handle();
    let blocking = reader.into_blocking_read(Handle::current());
    let counting = CountingReader::new(blocking, taps.compressed, taps.err, taps.progress);
    let feeder = Feeder {
        reader: counting,
        items: items.into_iter(),
        done: false,
    };
    let threads = cfg.decode_threads.max(1);
    let map = OrderedMap::new(
        feeder,
        move |(job, bytes): (Job, Vec<u8>)| match job {
            Job::Xz(b) => xz::decode_block(&header.unwrap_or([0; 12]), &bytes, &b),
            Job::Zstd(f) => zstd_seekable::decode_frame(&bytes, &f),
        },
        threads,
        threads * 2,
    );
    ParallelStream {
        reader: ConcatReader {
            map,
            cur: Vec::new(),
            pos: 0,
        },
        stats,
    }
}
