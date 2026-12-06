//! Adaptive concurrency against a real (local) HTTP server.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use zs_core::{ByteRange, Config};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};
use zs_reader::driver::AdaptiveParams;
use zs_reader::{ConnectionGate, OrderedRangeReader, ReaderParams};
use zs_testkit::fixtures::pseudo_random;
use zs_testkit::{Behavior, TestServer};

const KIB: u64 = 1024;

struct Run {
    secs: f64,
    peak: usize,
    end: usize,
}

async fn run(
    s: &TestServer,
    len: u64,
    max: usize,
    adaptive: Option<Duration>,
    start: usize,
) -> Run {
    let cfg = Config::default();
    let url = reqwest::Url::parse(&s.url("/f.bin")).unwrap();
    let ProbeOutcome::Ranged { source, .. } = probe_with(
        &url,
        &cfg,
        ClientOptions {
            force_http1: false,
            no_proxy: true,
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap() else {
        panic!("ranges expected")
    };
    let p = ReaderParams {
        range: ByteRange::new(0, len),
        block_size: 64 * KIB,
        window_blocks: 64,
        workers: max,
        hedge_after: Duration::from_secs(60),
        adaptive: adaptive.map(|interval| AdaptiveParams { start, interval }),
        steal: true,
    };
    let t = Instant::now();
    let mut r = OrderedRangeReader::spawn(
        Arc::new(source),
        p,
        ConnectionGate::new(max),
        CancellationToken::new(),
    );
    let mut n = 0u64;
    while let Some(b) = r.next_block().await.unwrap() {
        n += b.len() as u64;
    }
    assert_eq!(n, len);
    let st = r.stats();
    Run {
        secs: t.elapsed().as_secs_f64(),
        peak: st.peak_active_workers,
        end: st.active_workers,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_mode_reaches_80_percent_of_the_8_channel_rate_on_a_per_connection_throttle() {
    let len = 10 * 1024 * KIB; // 10 MiB; 8 channels at 256 KiB/s each take about 5 s
    let s = TestServer::start().await;
    s.add_file(
        "/f.bin",
        pseudo_random(1, len as usize),
        Behavior {
            throttle_bps: Some(256 * KIB),
            ..Behavior::default()
        },
    );
    let fixed = run(&s, len, 8, None, 8).await;
    let auto = run(&s, len, 16, Some(Duration::from_millis(500)), 4).await;
    println!(
        "fixed 8: {:.2}s, auto: {:.2}s peak {}",
        fixed.secs, auto.secs, auto.peak
    );
    // 1.25x on Linux (the 80% target). Shared macOS/Windows CI runners have noisy timers, so
    // they get 1.6x; a broken controller (stuck at 4 connections) would be ~2x.
    let factor = if cfg!(target_os = "linux") { 1.25 } else { 1.6 };
    assert!(
        auto.secs <= fixed.secs * factor,
        "auto {} vs fixed {}",
        auto.secs,
        fixed.secs
    );
    assert!(auto.secs < 10.0);
    assert!(auto.peak >= 6, "peak {}", auto.peak);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_globally_capped_server_does_not_end_above_8_workers() {
    let len = 6 * 1024 * KIB;
    let s = TestServer::start().await;
    s.add_file(
        "/f.bin",
        pseudo_random(2, len as usize),
        Behavior {
            global_bps: Some(2 * 1024 * KIB),
            ..Behavior::default()
        },
    );
    let auto = run(&s, len, 16, Some(Duration::from_millis(400)), 4).await;
    println!(
        "capped: {:.2}s peak {} end {}",
        auto.secs, auto.peak, auto.end
    );
    assert!(auto.end <= 8, "ended at {}", auto.end);
    assert!(auto.peak <= 8, "peak {}", auto.peak);
}
