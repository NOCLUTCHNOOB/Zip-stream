//! Pause, expiry, outages and link replacement.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use zs_core::{ByteRange, Config, Error, RangeSource};
use zs_net::{probe_with, ClientOptions, HttpSource, LinkState, ProbeOutcome};
use zs_testkit::fixtures::pseudo_random;
use zs_testkit::{Behavior, TestServer};

const LEN: usize = 400_000;

fn behavior(etag: &str) -> Behavior {
    Behavior {
        etag: Some(format!("\"{etag}\"")),
        ..Behavior::default()
    }
}

/// The link stops working: every further request gets `status`.
fn kill(server: &TestServer, path: &str, status: u16) {
    server.add_file(
        path,
        pseudo_random(1, LEN),
        Behavior {
            fail_first: Some((u32::MAX, status)),
            ..behavior("v1")
        },
    );
}

async fn open(
    server: &TestServer,
    path: &str,
    cfg: Config,
) -> (Arc<HttpSource>, CancellationToken) {
    let url = server.url(path).parse().unwrap();
    let opts = ClientOptions {
        force_http1: false,
        no_proxy: true,
    };
    let cancel = CancellationToken::new();
    match probe_with(&url, &cfg, opts, &cancel).await.unwrap() {
        ProbeOutcome::Ranged { source, .. } => (Arc::new(source), cancel),
        ProbeOutcome::NoRange { .. } => panic!("ranges expected"),
    }
}

fn read(
    source: &Arc<HttpSource>,
    range: ByteRange,
) -> tokio::task::JoinHandle<zs_core::Result<bytes::Bytes>> {
    let source = source.clone();
    tokio::spawn(async move { source.read_range(range).await })
}

async fn until(source: &HttpSource, state: LinkState) {
    for _ in 0..500 {
        if source.control().state() == state {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never became {state:?}");
}

#[tokio::test]
async fn pause_stops_a_transfer_mid_way_and_resume_finishes_it() {
    let server = TestServer::start().await;
    let data = pseudo_random(1, LEN);
    server.add_file(
        "/f",
        data.clone(),
        Behavior {
            throttle_bps: Some(1_000_000),
            ..behavior("v1")
        },
    );
    let cfg = Config {
        stall_timeout: Duration::from_millis(300),
        ..Config::default()
    };
    let (source, _) = open(&server, "/f", cfg).await;
    let task = read(&source, ByteRange::new(0, LEN as u64));
    tokio::time::sleep(Duration::from_millis(120)).await;
    source.control().pause();
    assert!(source.held());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let at = source.bytes_received();
    // Longer than the stall timeout: a pause is not a stall.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(source.bytes_received() == at && at < LEN as u64, "{at}");
    assert!(!task.is_finished());
    source.control().resume();
    assert_eq!(&task.await.unwrap().unwrap()[..], &data[..]);
}

#[tokio::test]
async fn stop_works_while_paused() {
    let server = TestServer::start().await;
    server.add_file("/f", pseudo_random(1, LEN), behavior("v1"));
    let (source, cancel) = open(&server, "/f", Config::default()).await;
    source.control().pause();
    let task = read(&source, ByteRange::new(0, 100));
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
}

#[tokio::test]
async fn without_holding_an_expired_link_still_fails() {
    let server = TestServer::start().await;
    server.add_file("/f", pseudo_random(1, LEN), behavior("v1"));
    let (source, _) = open(&server, "/f", Config::default()).await;
    kill(&server, "/f", 403);
    let e = source.read_range(ByteRange::new(0, 100)).await.unwrap_err();
    assert!(matches!(e, Error::HttpStatus(403)), "{e:?}");
}

#[tokio::test]
async fn an_expired_link_waits_for_a_new_one_for_the_same_file() {
    let server = TestServer::start().await;
    let data = pseudo_random(1, LEN);
    server.add_file("/old", data.clone(), behavior("v1"));
    server.add_file("/new", data.clone(), behavior("v1"));
    server.add_file("/other-size", pseudo_random(1, LEN + 1), behavior("v1"));
    server.add_file("/other-data", pseudo_random(2, LEN), behavior("v2"));
    // The same bytes under another stamp, as a mirror would serve them.
    server.add_file("/mirror", data.clone(), behavior("m9"));
    let (source, _) = open(&server, "/old", Config::default()).await;
    let control = source.control();
    control.hold_on_failure();
    source.read_range(ByteRange::new(0, 70_000)).await.unwrap();

    kill(&server, "/old", 403);
    let task = read(&source, ByteRange::new(70_000, 200_000));
    until(&source, LinkState::Expired).await;
    assert!(!task.is_finished());

    for wrong in ["/other-size", "/other-data"] {
        let e = control.replace(server.url(wrong).parse().unwrap()).await;
        assert!(matches!(e, Err(Error::RemoteChanged)), "{wrong}: {e:?}");
    }
    let e = control.replace(server.url("/old").parse().unwrap()).await;
    assert!(matches!(e, Err(Error::HttpStatus(403))), "{e:?}");
    assert_eq!(control.state(), LinkState::Expired);

    control
        .replace(server.url("/new").parse().unwrap())
        .await
        .unwrap();
    assert_eq!(&task.await.unwrap().unwrap()[..], &data[70_000..200_000]);

    control
        .replace(server.url("/mirror").parse().unwrap())
        .await
        .unwrap();
    let got = source.read_range(ByteRange::new(5, 500)).await.unwrap();
    assert_eq!(&got[..], &data[5..500]);
}

#[tokio::test]
async fn a_redirecting_link_is_refreshed_without_asking() {
    let server = TestServer::start().await;
    let data = pseudo_random(1, LEN);
    server.add_file("/signed-1", data.clone(), behavior("v1"));
    server.add_file("/signed-2", data.clone(), behavior("v1"));
    server.add_redirect("/download", "/signed-1");
    let (source, _) = open(&server, "/download", Config::default()).await;
    source.control().hold_on_failure();
    kill(&server, "/signed-1", 403);
    server.add_redirect("/download", "/signed-2");
    let got = source.read_range(ByteRange::new(10, 20)).await.unwrap();
    assert_eq!(&got[..], &data[10..20]);
    assert_eq!(source.control().state(), LinkState::Running);
}

#[tokio::test]
async fn an_outage_is_waited_out() {
    let server = TestServer::start().await;
    let data = pseudo_random(1, LEN);
    server.add_file("/f", data.clone(), behavior("v1"));
    let cfg = Config {
        retries: 1,
        ..Config::default()
    };
    let (source, _) = open(&server, "/f", cfg).await;
    let control = source.control();
    control.hold_on_failure();
    control.set_offline_retry(Duration::from_millis(100));
    server.add_file(
        "/f",
        data.clone(),
        Behavior {
            fail_first: Some((5, 502)),
            ..behavior("v1")
        },
    );
    let task = read(&source, ByteRange::new(0, 100));
    until(&source, LinkState::Offline).await;
    assert_eq!(&task.await.unwrap().unwrap()[..], &data[..100]);
    assert_eq!(control.state(), LinkState::Running);
}
