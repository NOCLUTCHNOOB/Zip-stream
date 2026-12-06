//! A server that misbehaves in the ways a real network or a malicious host can. A scripted
//! raw TCP server answers the probe honestly and then breaks the rules on a later request.
//! Every case must end in an error (never in wrong bytes) and must not hang.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use zs_core::{ByteRange, Config, Error, RangeSource};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};

const TOTAL: usize = 100_000;

#[derive(Clone)]
enum After {
    Close,
    /// Keep the socket open and silent.
    Hang,
    /// Send the body one byte at a time with this pause between bytes.
    Drip(Duration),
}

#[derive(Clone)]
struct Reply {
    head: String,
    body: Vec<u8>,
    after: After,
}

type Script = Arc<dyn Fn(usize, Option<(u64, u64)>) -> Reply + Send + Sync>;

fn data() -> Vec<u8> {
    (0..TOTAL).map(|i| (i % 251) as u8).collect()
}

fn partial(start: u64, end_excl: u64, total: usize, body: Vec<u8>) -> Reply {
    Reply {
        head: format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
            start,
            end_excl - 1,
            body.len()
        ),
        body,
        after: After::Close,
    }
}

/// The honest answer for a request: the requested slice of the file.
fn honest(range: Option<(u64, u64)>) -> Reply {
    let d = data();
    let (s, e) = range.unwrap_or((0, TOTAL as u64));
    let e = e.min(TOTAL as u64);
    partial(s, e, TOTAL, d[s as usize..e as usize].to_vec())
}

async fn serve(script: Script) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(Mutex::new(0usize));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let idx = {
                let mut g = count.lock().unwrap();
                *g += 1;
                *g - 1
            };
            let script = script.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut got = Vec::new();
                loop {
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    got.extend_from_slice(&buf[..n]);
                    if got.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&got).to_lowercase();
                let range = text
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .and_then(|r| {
                        let (a, b) = r.trim().split_once('-')?;
                        Some((a.parse().ok()?, b.parse::<u64>().ok()? + 1))
                    });
                let r = script(idx, range);
                let _ = sock.write_all(r.head.as_bytes()).await;
                match r.after {
                    After::Close => {
                        let _ = sock.write_all(&r.body).await;
                    }
                    After::Hang => {
                        let _ = sock.write_all(&r.body).await;
                        tokio::time::sleep(Duration::from_secs(120)).await;
                    }
                    After::Drip(gap) => {
                        for b in r.body {
                            if sock.write_all(&[b]).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(gap).await;
                        }
                    }
                }
            });
        }
    });
    format!("http://{addr}/f.bin")
}

fn cfg() -> Config {
    Config {
        retries: 1,
        request_timeout: Duration::from_secs(5),
        stall_timeout: Duration::from_millis(400),
        ..Config::default()
    }
}

async fn source(url: &str) -> Arc<dyn RangeSource> {
    let out = probe_with(
        &reqwest::Url::parse(url).unwrap(),
        &cfg(),
        ClientOptions {
            force_http1: true,
            no_proxy: true,
        },
        &CancellationToken::new(),
    )
    .await
    .expect("the probe is answered honestly");
    match out {
        ProbeOutcome::Ranged { source, .. } => Arc::new(source),
        ProbeOutcome::NoRange { .. } => panic!("expected a ranged source"),
    }
}

/// Honest for request 0 (the probe), `bad` afterwards.
fn after_probe(bad: impl Fn((u64, u64)) -> Reply + Send + Sync + 'static) -> Script {
    Arc::new(move |i, r| match (i, r) {
        (0, r) => honest(r),
        (_, Some(r)) => bad(r),
        (_, None) => honest(None),
    })
}

async fn read(
    src: &Arc<dyn RangeSource>,
    a: u64,
    b: u64,
) -> (Result<bytes::Bytes, Error>, Duration) {
    let t = Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        src.read_range(ByteRange::new(a, b)),
    )
    .await
    .expect("the read must not hang");
    (r, t.elapsed())
}

#[tokio::test]
async fn an_honest_server_returns_exactly_the_requested_bytes() {
    let url = serve(Arc::new(|_, r| honest(r))).await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 9000).await;
    assert_eq!(&r.unwrap()[..], &data()[5000..9000]);
}

#[tokio::test]
async fn more_bytes_than_content_range_claims_is_an_error() {
    // Headers say 1000 bytes; 3000 follow. The extra must never come back as data.
    let url = serve(after_probe(|(s, e)| {
        let mut rep = honest(Some((s, e)));
        rep.body.extend_from_slice(&[0xEE; 2000]);
        rep
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 6000).await;
    if let Ok(b) = r {
        assert_eq!(
            &b[..],
            &data()[5000..6000],
            "extra bytes leaked into the result"
        );
    }
    // A Content-Length larger than the range is refused outright.
    let url = serve(after_probe(|(s, e)| {
        let mut body = data()[s as usize..e as usize].to_vec();
        body.extend_from_slice(&[0xEE; 500]);
        partial(s, e, TOTAL, body)
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 6000).await;
    assert!(r.is_err(), "{r:?}");
}

#[tokio::test]
async fn a_body_that_ends_early_is_an_error() {
    let url = serve(after_probe(|(s, e)| {
        let mut rep = honest(Some((s, e)));
        rep.body.truncate(300); // headers still promise the full length
        rep
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 9000).await;
    assert!(r.is_err(), "{r:?}");
}

#[tokio::test]
async fn a_size_change_mid_run_is_an_error() {
    let url = serve(after_probe(|(s, e)| {
        // Same slice, but the server now claims a different total.
        partial(s, e, TOTAL + 777, data()[s as usize..e as usize].to_vec())
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 6000).await;
    assert!(r.is_err(), "{r:?}");
}

#[tokio::test]
async fn an_etag_change_mid_run_is_an_error() {
    let url = serve(after_probe(|(s, e)| {
        let mut rep = honest(Some((s, e)));
        rep.head = rep.head.replace("ETag: \"v1\"", "ETag: \"v2\"");
        rep
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 6000).await;
    assert!(r.is_err(), "{r:?}");
}

#[tokio::test]
async fn a_200_answer_to_a_range_request_is_an_error() {
    let url = serve(after_probe(|_| Reply {
        head: format!("HTTP/1.1 200 OK\r\nContent-Length: {TOTAL}\r\nConnection: close\r\n\r\n"),
        body: data(),
        after: After::Close,
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 6000).await;
    assert!(r.is_err(), "{r:?}");
}

#[tokio::test]
async fn a_wrong_slice_in_content_range_is_an_error() {
    // Asked for 5000.., answered with the bytes of 0.. under a Content-Range for 0..
    let url = serve(after_probe(|(s, e)| {
        let n = e - s;
        partial(0, n, TOTAL, data()[..n as usize].to_vec())
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 6000).await;
    assert!(r.is_err(), "{r:?}");
}

#[tokio::test]
async fn content_encoding_on_a_range_response_is_unsupported() {
    let url = serve(after_probe(|(s, e)| {
        let mut rep = honest(Some((s, e)));
        rep.head = rep.head.replace(
            "Connection: close",
            "Content-Encoding: gzip\r\nConnection: close",
        );
        rep
    }))
    .await;
    let src = source(&url).await;
    let (r, _) = read(&src, 5000, 6000).await;
    assert!(
        matches!(r, Err(Error::Unsupported(ref m)) if m.contains("content-encoding")),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_slow_loris_sender_trips_the_stall_timeout() {
    // Headers promise 4000 bytes, then one byte every 2 s.
    let url = serve(after_probe(|(s, e)| {
        let mut rep = honest(Some((s, e)));
        rep.after = After::Drip(Duration::from_secs(2));
        rep
    }))
    .await;
    let src = source(&url).await;
    let (r, took) = read(&src, 5000, 9000).await;
    assert!(r.is_err(), "{r:?}");
    assert!(took < Duration::from_secs(10), "took {took:?}");

    // Headers and then nothing at all.
    let url = serve(after_probe(|(s, e)| {
        let mut rep = honest(Some((s, e)));
        rep.body.truncate(0);
        rep.after = After::Hang;
        rep
    }))
    .await;
    let src = source(&url).await;
    let (r, took) = read(&src, 5000, 9000).await;
    assert!(r.is_err(), "{r:?}");
    assert!(took < Duration::from_secs(10), "took {took:?}");
}
