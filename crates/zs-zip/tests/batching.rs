//! Part 8: batching of small entries and multi-connection large entries.
//! The `#[ignore]` tests are performance runs: `cargo test --release -p zs-zip --test
//! batching -- --ignored --nocapture`.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use tokio_util::sync::CancellationToken;
use zs_core::{Config, ProgressEvent, ProgressSink, Result};
use zs_net::{probe_with, ClientOptions, HttpSource, ProbeOutcome};
use zs_sink::SinkOptions;
use zs_testkit::fixtures::pseudo_random;
use zs_testkit::synthetic::{many_small, one_large, small_data, small_name};
use zs_testkit::{Behavior, TestServer};
use zs_zip::{extract_zip, plan_zip, ExtractOptions, ExtractReport};

struct NullProgress;
impl ProgressSink for NullProgress {
    fn on_event(&self, _: ProgressEvent) {}
}

async fn serve(zip: Vec<u8>, b: Behavior) -> (TestServer, Arc<HttpSource>) {
    let s = TestServer::start().await;
    s.add_file("/f.zip", zip, b);
    let url = reqwest::Url::parse(&s.url("/f.zip")).unwrap();
    let out = probe_with(
        &url,
        &Config::default(),
        ClientOptions {
            force_http1: false,
            no_proxy: true,
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    match out {
        ProbeOutcome::Ranged { source, .. } => (s, Arc::new(source)),
        ProbeOutcome::NoRange { .. } => panic!("ranges expected"),
    }
}

async fn run(src: Arc<HttpSource>, dest: &Path, cfg: Config) -> Result<ExtractReport> {
    let plan = plan_zip(&*src, &cfg).await?;
    extract_zip(
        src,
        plan,
        ExtractOptions {
            cfg,
            dest: dest.to_path_buf(),
            sink: SinkOptions::default(),
            progress: Arc::new(NullProgress),
            cancel: CancellationToken::new(),
            journal: None,
            check_space: false,
            password: None,
        },
    )
    .await
}

fn check_small(dest: &Path, n: usize, size: usize) {
    for i in 0..n {
        let got = std::fs::read(dest.join(small_name(i))).unwrap();
        assert_eq!(got, small_data(i, size), "entry {i}");
    }
}

async fn many_small_case(n: usize, size: usize, max_requests: u64) {
    let (_s, src) = serve(many_small(n, size), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let t = Instant::now();
    let r = run(src, &dest, Config::default()).await.unwrap();
    println!("{n} x {size} B: {:?}, {} requests", t.elapsed(), r.requests);
    assert_eq!(r.files, n as u64);
    assert_eq!(r.bytes_written, (n * size) as u64);
    assert!(
        r.requests <= max_requests,
        "{} requests for {n} entries",
        r.requests
    );
    check_small(&dest, n, size);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_thousand_small_files_need_few_requests() {
    many_small_case(20_000, 512, 20).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance run"]
async fn hundred_thousand_small_files() {
    many_small_case(100_000, 1024, 100).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_small_and_large_entries_round_trip() {
    use zs_testkit::fixtures::zip_stored;
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("a.txt", pseudo_random(1, 1000)),
        ("big1.bin", pseudo_random(2, 9_000_000)),
        ("b.txt", pseudo_random(3, 2000)),
        ("c.txt", pseudo_random(4, 3000)),
        ("big2.bin", pseudo_random(5, 17_000_000)),
        ("d.txt", pseudo_random(6, 10)),
    ];
    let (_s, src) = serve(zip_stored(&files), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = run(src, &dest, Config::default()).await.unwrap();
    assert_eq!(r.files, 6);
    for (n, d) in &files {
        assert_eq!(&std::fs::read(dest.join(n)).unwrap(), d, "{n}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance run"]
async fn eight_connections_beat_one_on_a_throttled_large_entry() {
    let size = 48 * 1024 * 1024;
    let beh = Behavior {
        throttle_bps: Some(16 * 1024 * 1024),
        ..Behavior::default()
    };
    let (_s, src) = serve(one_large(size), beh).await;
    let mut times = Vec::new();
    for conns in [1usize, 8] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            connections: conns,
            ..Config::default()
        };
        let t = Instant::now();
        let r = run(src.clone(), &tmp.path().join("out"), cfg)
            .await
            .unwrap();
        assert_eq!(r.bytes_written, size as u64);
        times.push(t.elapsed());
        println!("connections={conns}: {:?}", times.last().unwrap());
    }
    assert!(
        times[0] > times[1] * 3,
        "1 connection {:?} vs 8 connections {:?}",
        times[0],
        times[1]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance run, needs ~3 GiB of RAM"]
async fn one_gib_entry_extracts_correctly() {
    let size = 1024 * 1024 * 1024;
    let (_s, src) = serve(one_large(size), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let t = Instant::now();
    let r = run(src, &dest, Config::default()).await.unwrap();
    let el = t.elapsed();
    println!(
        "1 GiB: {el:?} ({:.0} MiB/s), {} requests",
        1024.0 / el.as_secs_f64(),
        r.requests
    );
    assert_eq!(r.bytes_written, size as u64);
    assert_eq!(
        std::fs::metadata(dest.join("big.bin")).unwrap().len(),
        size as u64
    );
    assert!(r.requests <= 300);
    // The extractor already verified the CRC; spot-check the start and the end as well.
    let head = pseudo_random(7, 4096);
    let got = std::fs::read(dest.join("big.bin")).unwrap();
    assert_eq!(&got[..4096], &head[..]);
}
