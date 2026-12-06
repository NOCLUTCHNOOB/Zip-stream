//! Slow-channel behaviour against a real (local) HTTP server.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use zs_core::{ByteRange, Config};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};
use zs_reader::{ConnectionGate, OrderedRangeReader, ReaderParams};
use zs_testkit::fixtures::pseudo_random;
use zs_testkit::{Behavior, TestServer};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

struct Run {
    secs: f64,
    steals: u64,
    hedges: u64,
}

async fn run(b: Behavior, len: u64, block: u64, steal: bool, hedge: bool) -> Run {
    let data = pseudo_random(3, len as usize);
    let s = TestServer::start().await;
    s.add_file("/f.bin", data.clone(), b);
    let cfg = Config::default();
    let url = reqwest::Url::parse(&s.url("/f.bin")).unwrap();
    let ProbeOutcome::Ranged { source, .. } = probe_with(
        &url,
        &cfg,
        ClientOptions {
            force_http1: true,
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
        block_size: block,
        window_blocks: (len / block) as usize,
        workers: 8,
        // Without hedging the end-game duplicate never starts.
        hedge_after: if hedge {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(3600)
        },
        adaptive: None,
        steal,
    };
    let t = Instant::now();
    let mut r = OrderedRangeReader::spawn(
        Arc::new(source),
        p,
        ConnectionGate::new(8),
        CancellationToken::new(),
    );
    let mut got = Vec::new();
    while let Some(b) = r.next_block().await.unwrap() {
        got.extend_from_slice(&b);
    }
    let secs = t.elapsed().as_secs_f64();
    assert!(got == data, "output differs");
    let st = r.stats();
    Run {
        secs,
        steals: st.steals,
        hedges: st.hedges,
    }
}

fn fast() -> Behavior {
    Behavior {
        throttle_bps: Some(2 * MIB),
        ..Behavior::default()
    }
}

fn one_slow() -> Behavior {
    Behavior {
        slow_connections: Some((1, 20 * KIB)),
        ..fast()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_slow_channel_in_eight_costs_at_most_half_again() {
    let (len, block) = (16 * MIB, MIB);
    let base = run(fast(), len, block, true, true).await;
    let with = run(one_slow(), len, block, true, true).await;
    println!(
        "all fast: {:.2}s | 1 of 8 slow, stealing on: {:.2}s ({} steals, {} hedges)",
        base.secs, with.secs, with.steals, with.hedges
    );
    // 1.5x on Linux. Shared macOS/Windows CI runners have noisy timers, so they get a wider
    // bound; without stealing the slow channel would cost ~50 s here, so 2.5x still proves it.
    let factor = if cfg!(target_os = "linux") { 1.5 } else { 2.5 };
    assert!(
        with.secs <= base.secs * factor,
        "slow channel cost {:.2}s vs {:.2}s",
        with.secs,
        base.secs
    );
}

/// `cargo test --release -p zs-reader --test steal comparison -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "prints numbers for docs/BENCH.md"]
async fn comparison_with_and_without_stealing() {
    let (len, block) = (32 * MIB, 4 * MIB);
    let base = run(fast(), len, block, true, true).await;
    let both = run(one_slow(), len, block, true, true).await;
    let hedge_only = run(one_slow(), len, block, false, true).await;
    println!("all fast:                {:.2}s", base.secs);
    println!(
        "1 slow, steal + hedge:   {:.2}s ({} steals, {} hedges)",
        both.secs, both.steals, both.hedges
    );
    println!(
        "1 slow, hedge only:      {:.2}s ({} hedges)",
        hedge_only.secs, hedge_only.hedges
    );
}
