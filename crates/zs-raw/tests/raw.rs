use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Error, NoProgress, RangeSource, Result, SourceIdentity,
};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};
use zs_raw::{download_raw, download_sequential, RawOptions};
use zs_testkit::fixtures::pseudo_random;
use zs_testkit::{Behavior, TestServer};

/// In-memory source that records every range asked for.
struct Mem {
    data: Vec<u8>,
    id: SourceIdentity,
    log: Mutex<Vec<ByteRange>>,
    /// Fail every request for blocks starting at or after this offset.
    fail_from: Option<u64>,
}

impl Mem {
    fn new(data: Vec<u8>, etag: &str) -> Arc<Self> {
        Self::with_fail(data, etag, None)
    }
    fn with_fail(data: Vec<u8>, etag: &str, fail_from: Option<u64>) -> Arc<Self> {
        let id = SourceIdentity {
            total_len: data.len() as u64,
            etag: Some(etag.into()),
            last_modified: None,
            accepts_ranges: true,
        };
        Arc::new(Self {
            data,
            id,
            log: Mutex::new(Vec::new()),
            fail_from,
        })
    }
    fn ranges(&self) -> Vec<ByteRange> {
        let mut v = self.log.lock().unwrap().clone();
        v.sort_by_key(|r| r.start);
        v
    }
}

#[async_trait::async_trait]
impl RangeSource for Mem {
    fn identity(&self) -> &SourceIdentity {
        &self.id
    }
    async fn read_range(&self, r: ByteRange) -> Result<Bytes> {
        if self.fail_from.is_some_and(|f| r.start >= f) {
            return Err(Error::HttpStatus(404));
        }
        self.log.lock().unwrap().push(r);
        Ok(Bytes::copy_from_slice(
            &self.data[r.start as usize..r.end as usize],
        ))
    }
    async fn read_suffix(&self, _n: u64) -> Result<Bytes> {
        Err(Error::RangeUnsupported)
    }
    async fn open_full_stream(&self) -> Result<ByteStream> {
        Err(Error::RangeUnsupported)
    }
}

const B: u64 = 64 * 1024;

fn opts(out: &Path, block: u64, conns: usize) -> RawOptions {
    RawOptions {
        cfg: Config {
            connections: conns,
            block_size: block,
            ..Config::default()
        },
        out: out.to_path_buf(),
        overwrite: false,
        replace: false,
        partial_suffix: false,
        crc32: None,
        progress: Arc::new(NoProgress),
        cancel: CancellationToken::new(),
    }
}

fn sidecar(out: &Path) -> std::path::PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".zsj");
    s.into()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn size_not_a_multiple_of_the_block_is_byte_identical() {
    let data = pseudo_random(1, 1_000_003);
    let src = Mem::new(data.clone(), "\"v1\"");
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("f.bin");
    let r = download_raw(src.clone(), opts(&out, 64 * 1024, 8))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert_eq!(r.bytes, 1_000_003);
    assert_eq!(src.ranges().len(), 16);
    assert!(!sidecar(&out).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_length_file_is_created_without_a_sidecar() {
    let src = Mem::new(Vec::new(), "\"v1\"");
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("empty");
    download_raw(src, opts(&out, B, 4)).await.unwrap();
    assert_eq!(std::fs::metadata(&out).unwrap().len(), 0);
    assert!(!sidecar(&out).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_an_abort_fetches_only_the_missing_blocks() {
    let data = pseudo_random(2, 20 * B as usize);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("f.bin");
    // First run: blocks from 12 KiB on fail, so exactly blocks 0..12 can land.
    let first = Mem::with_fail(data.clone(), "\"v1\"", Some(12 * B));
    let r = download_raw(first, opts(&out, B, 2)).await;
    assert!(matches!(r, Err(Error::HttpStatus(404))), "{r:?}");
    assert!(sidecar(&out).exists());
    assert_eq!(std::fs::metadata(&out).unwrap().len(), 20 * B);
    // Without --overwrite the unfinished file is not silently reused for another object.
    let second = Mem::new(data.clone(), "\"v1\"");
    let rep = download_raw(second.clone(), opts(&out, B, 3))
        .await
        .unwrap();
    assert!(rep.resumed_blocks > 0 && rep.resumed_blocks <= 12);
    let asked: u64 = second.ranges().iter().map(ByteRange::len).sum();
    assert_eq!(asked, (20 - rep.resumed_blocks) * B);
    assert!(second.ranges().iter().all(|r| r.len() == B));
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert!(!sidecar(&out).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_etag_on_resume_is_remote_changed() {
    let data = pseudo_random(3, 8 * B as usize);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("f.bin");
    let first = Mem::with_fail(data.clone(), "\"v1\"", Some(4 * B));
    assert!(download_raw(first, opts(&out, B, 1)).await.is_err());
    let second = Mem::new(data.clone(), "\"v2\"");
    let r = download_raw(second.clone(), opts(&out, B, 2)).await;
    assert!(matches!(r, Err(Error::RemoteChanged)), "{r:?}");
    assert!(second.ranges().is_empty());
    assert!(sidecar(&out).exists(), "the sidecar must survive");
    // --overwrite starts over.
    let mut o = opts(&out, B, 2);
    o.overwrite = true;
    download_raw(second, o).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn partial_suffix_leaves_only_the_zsdl_file_until_done() {
    let data = pseudo_random(4, 6 * B as usize);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("f.bin");
    let zsdl = d.path().join("f.bin.zsdl");
    let mut o = opts(&out, B, 1);
    o.partial_suffix = true;
    let r = download_raw(Mem::with_fail(data.clone(), "\"v\"", Some(3 * B)), o).await;
    assert!(r.is_err());
    assert!(zsdl.exists() && !out.exists());
    let mut o = opts(&out, B, 2);
    o.partial_suffix = true;
    download_raw(Mem::new(data.clone(), "\"v\""), o)
        .await
        .unwrap();
    assert!(!zsdl.exists() && out.exists());
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crc_check_passes_and_a_wrong_crc_fails_keeping_the_sidecar() {
    let data = pseudo_random(5, 300_000);
    let good = crc32fast::hash(&data);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("f.bin");
    let mut o = opts(&out, B, 4);
    o.crc32 = Some(good);
    download_raw(Mem::new(data.clone(), "\"v\""), o)
        .await
        .unwrap();

    let bad = d.path().join("g.bin");
    let mut o = opts(&bad, B, 4);
    o.crc32 = Some(good ^ 1);
    let r = download_raw(Mem::new(data.clone(), "\"v\""), o).await;
    assert!(matches!(r, Err(Error::CrcMismatch { .. })), "{r:?}");
    assert!(
        sidecar(&bad).exists(),
        "no sidecar removal before verification"
    );
    // The resumed run recomputes CRCs of blocks it did not fetch itself.
    let mut o = opts(&bad, B, 4);
    o.crc32 = Some(good);
    let rep = download_raw(Mem::new(data, "\"v\""), o).await.unwrap();
    assert_eq!(rep.resumed_blocks, rep.blocks);
    assert!(!sidecar(&bad).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_existing_output_is_refused_without_overwrite() {
    let data = pseudo_random(6, 4 * B as usize);
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("f.bin");
    std::fs::write(&out, b"mine").unwrap();
    let r = download_raw(Mem::new(data.clone(), "\"v\""), opts(&out, B, 2)).await;
    assert!(matches!(r, Err(Error::Io(_))), "{r:?}");
    assert_eq!(std::fs::read(&out).unwrap(), b"mine");
    let mut o = opts(&out, B, 2);
    o.overwrite = true;
    download_raw(Mem::new(data.clone(), "\"v\""), o)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

async fn probe(s: &TestServer, path: &str, cfg: &Config) -> ProbeOutcome {
    let url = reqwest::Url::parse(&s.url(path)).unwrap();
    probe_with(
        &url,
        cfg,
        ClientOptions {
            force_http1: false,
            no_proxy: true,
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_32_mib_file_over_http_with_8_connections_is_identical() {
    let data = pseudo_random(7, 32 << 20);
    let s = TestServer::start().await;
    s.add_file("/big.bin", data.clone(), Behavior::default());
    let o = opts(Path::new("unused"), 1 << 20, 8);
    let ProbeOutcome::Ranged { source, .. } = probe(&s, "/big.bin", &o.cfg).await else {
        panic!("expected ranges");
    };
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("big.bin");
    download_raw(Arc::new(source), opts(&out, 1 << 20, 8))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_ranges_still_produces_the_right_file() {
    let data = pseudo_random(8, 3_000_000);
    let s = TestServer::start().await;
    s.add_file(
        "/n.bin",
        data.clone(),
        Behavior {
            ranges: false,
            ..Behavior::default()
        },
    );
    let o = opts(Path::new("unused"), 1 << 20, 8);
    let ProbeOutcome::NoRange {
        total_len,
        first_chunk,
        rest,
        ..
    } = probe(&s, "/n.bin", &o.cfg).await
    else {
        panic!("expected no ranges");
    };
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("n.bin");
    let mut o = opts(&out, 1 << 20, 8);
    o.crc32 = Some(crc32fast::hash(&data));
    download_sequential(first_chunk, rest, total_len, o)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert!(!sidecar(&out).exists());
}

/// `cargo test --release -p zs-raw --test raw -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance run"]
async fn throttled_server_is_at_least_5x_faster_with_8_connections() {
    let data = pseudo_random(9, 16 << 20);
    let s = TestServer::start().await;
    s.add_file(
        "/t.bin",
        data,
        Behavior {
            throttle_bps: Some(2 << 20),
            ..Behavior::default()
        },
    );
    let mut times = Vec::new();
    for conns in [1usize, 8] {
        let o = opts(Path::new("unused"), 1 << 20, conns);
        let ProbeOutcome::Ranged { source, .. } = probe(&s, "/t.bin", &o.cfg).await else {
            panic!("expected ranges");
        };
        let d = tempfile::tempdir().unwrap();
        let t = std::time::Instant::now();
        download_raw(Arc::new(source), opts(&d.path().join("t"), 1 << 20, conns))
            .await
            .unwrap();
        times.push(t.elapsed().as_secs_f64());
        println!("connections={conns}: {:.2}s", times[times.len() - 1]);
    }
    assert!(times[0] / times[1] >= 5.0, "{times:?}");
}

/// `cargo test --release -p zs-raw --test raw one_gib -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance run, needs 1 GiB RAM and 1 GiB disk"]
async fn one_gib_over_loopback() {
    let chunk = pseudo_random(12, 1 << 20);
    let data: Vec<u8> = chunk.iter().copied().cycle().take(1 << 30).collect();
    let s = TestServer::start().await;
    s.add_file("/g.bin", data, Behavior::default());
    for conns in [8usize, 1] {
        let o = opts(Path::new("unused"), 4 << 20, conns);
        let ProbeOutcome::Ranged { source, .. } = probe(&s, "/g.bin", &o.cfg).await else {
            panic!("expected ranges");
        };
        let d = tempfile::tempdir().unwrap();
        let t = std::time::Instant::now();
        download_raw(Arc::new(source), opts(&d.path().join("g"), 4 << 20, conns))
            .await
            .unwrap();
        let el = t.elapsed().as_secs_f64();
        println!("connections={conns}: {el:.2}s, {:.0} MiB/s", 1024.0 / el);
    }
}
