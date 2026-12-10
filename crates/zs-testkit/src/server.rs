//! A local HTTP server with Range support and fault injection.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use axum::Router;
use bytes::Bytes;
use zs_core::ByteRange;

use crate::range_parse::{parse_range_header, RangeParse};

const CHUNK: usize = 16 * 1024;
const CHANGED_ETAG: &str = "\"changed-etag\"";

/// How one served file misbehaves. `Behavior::default()` is a well-behaved server.
#[derive(Clone, Debug)]
pub struct Behavior {
    /// false: ignore `Range` and always answer 200 with the whole body.
    pub ranges: bool,
    /// Sent as `ETag` (include the quotes, e.g. `"\"v1\""`).
    pub etag: Option<String>,
    /// Delay before every response.
    pub latency: Duration,
    /// Body bytes per second (per response).
    pub throttle_bps: Option<u64>,
    /// The first N requests for this file return this status.
    pub fail_first: Option<(u32, u16)>,
    /// Abort the connection mid-body after this many bytes, once per file.
    pub drop_after_bytes: Option<u64>,
    /// After this many requests the ETag changes.
    pub change_etag_after_requests: Option<u32>,
    /// Requests whose start offset is at or above the value get this extra delay.
    pub slow_range_start: Option<(u64, Duration)>,
    /// Body bytes per second shared by every connection to this file (one shared pipe).
    pub global_bps: Option<u64>,
    /// The first `count` distinct TCP connections (identified by peer port) to this file are
    /// throttled to `bps` bytes per second; later connections are not.
    pub slow_connections: Option<(usize, u64)>,
    /// Sent as `Content-Disposition` (the whole header value).
    pub content_disposition: Option<String>,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            ranges: true,
            etag: None,
            latency: Duration::ZERO,
            throttle_bps: None,
            fail_first: None,
            drop_after_bytes: None,
            change_etag_after_requests: None,
            slow_range_start: None,
            global_bps: None,
            slow_connections: None,
            content_disposition: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RequestRecord {
    pub method: String,
    pub path: String,
    pub range: Option<String>,
    pub if_range: Option<String>,
    pub accept_encoding: Option<String>,
    pub at: Instant,
}

struct FileEntry {
    data: Arc<Vec<u8>>,
    behavior: Behavior,
    requests: AtomicU32,
    dropped: AtomicBool,
    /// When the shared pipe is next free (for `global_bps`).
    pipe: Arc<Mutex<Instant>>,
    /// Peer ports in order of first appearance (for `slow_connections`).
    conns: Mutex<Vec<u16>>,
}

#[derive(Default)]
struct Inner {
    files: Mutex<HashMap<String, Arc<FileEntry>>>,
    log: Mutex<Vec<RequestRecord>>,
    redirects: Mutex<HashMap<String, String>>,
    bytes_served: AtomicU64,
}

pub struct TestServer {
    addr: SocketAddr,
    inner: Arc<Inner>,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    /// Starts a server on an OS-assigned port of 127.0.0.1.
    pub async fn start() -> TestServer {
        let inner = Arc::new(Inner::default());
        let app = Router::new().fallback(handle).with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("testkit: bind 127.0.0.1:0");
        let addr = listener.local_addr().expect("testkit: local_addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        TestServer {
            addr,
            inner,
            handle,
        }
    }

    pub fn add_file(&self, path: &str, bytes: Vec<u8>, behavior: Behavior) {
        let key = normalize(path);
        let entry = Arc::new(FileEntry {
            data: Arc::new(bytes),
            behavior,
            requests: AtomicU32::new(0),
            dropped: AtomicBool::new(false),
            pipe: Arc::new(Mutex::new(Instant::now())),
            conns: Mutex::new(Vec::new()),
        });
        self.inner
            .files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, entry);
    }

    /// Requests for `from` answer `302 Location: to` (`to` may be a path or a full URL).
    pub fn add_redirect(&self, from: &str, to: &str) {
        self.inner
            .redirects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(normalize(from), to.to_string());
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, normalize(path))
    }

    pub fn requests(&self) -> Vec<RequestRecord> {
        self.inner
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn requests_for(&self, path: &str) -> Vec<RequestRecord> {
        let key = normalize(path);
        self.requests()
            .into_iter()
            .filter(|r| r.path == key)
            .collect()
    }

    /// Total body bytes written to clients so far.
    pub fn bytes_served(&self) -> u64 {
        self.inner.bytes_served.load(Ordering::SeqCst)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn normalize(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

fn header_string(h: &HeaderMap, name: header::HeaderName) -> Option<String> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn status_only(code: StatusCode) -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = code;
    r
}

async fn handle(
    State(inner): State<Arc<Inner>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path().to_string();
    let range_hdr = header_string(&headers, header::RANGE);
    let if_range = header_string(&headers, header::IF_RANGE);
    inner
        .log
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(RequestRecord {
            method: method.to_string(),
            path: path.clone(),
            range: range_hdr.clone(),
            if_range: if_range.clone(),
            accept_encoding: header_string(&headers, header::ACCEPT_ENCODING),
            at: Instant::now(),
        });

    let redirect = inner
        .redirects
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path)
        .cloned();
    if let Some(to) = redirect {
        let mut r = status_only(StatusCode::FOUND);
        if let Ok(v) = HeaderValue::from_str(&to) {
            r.headers_mut().insert(header::LOCATION, v);
        }
        return r;
    }

    let entry = inner
        .files
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path)
        .cloned();
    let Some(entry) = entry else {
        return status_only(StatusCode::NOT_FOUND);
    };
    if method != Method::GET && method != Method::HEAD {
        return status_only(StatusCode::METHOD_NOT_ALLOWED);
    }
    let b = &entry.behavior;
    let n = entry.requests.fetch_add(1, Ordering::SeqCst);

    if let Some((count, code)) = b.fail_first {
        if n < count {
            return status_only(
                StatusCode::from_u16(code).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
            );
        }
    }
    let etag: Option<String> = match b.change_etag_after_requests {
        Some(k) if n >= k => Some(CHANGED_ETAG.to_string()),
        _ => b.etag.clone(),
    };

    if !b.latency.is_zero() {
        tokio::time::sleep(b.latency).await;
    }

    let total = entry.data.len() as u64;
    let parsed = match (&range_hdr, b.ranges) {
        (Some(v), true) => parse_range_header(v, total),
        _ => RangeParse::Full,
    };
    // If-Range: a validator that does not match means "send the whole thing".
    let parsed = match (&if_range, &etag, parsed) {
        (Some(v), cur, RangeParse::Partial(_)) if cur.as_deref() != Some(v.as_str()) => {
            RangeParse::Full
        }
        (_, _, p) => p,
    };

    if let (RangeParse::Partial(r), Some((from, extra))) = (&parsed, b.slow_range_start) {
        if r.start >= from {
            tokio::time::sleep(extra).await;
        }
    }

    let mut resp = Response::new(Body::empty());
    let hv = |s: &str| HeaderValue::from_str(s).unwrap_or(HeaderValue::from_static(""));
    if b.ranges {
        resp.headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    if let Some(e) = &etag {
        resp.headers_mut().insert(header::ETAG, hv(e));
    }
    if let Some(d) = &b.content_disposition {
        resp.headers_mut()
            .insert(header::CONTENT_DISPOSITION, hv(d));
    }

    let range = match parsed {
        RangeParse::Unsatisfiable => {
            *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            resp.headers_mut()
                .insert(header::CONTENT_RANGE, hv(&format!("bytes */{total}")));
            return resp;
        }
        RangeParse::Partial(r) => {
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            resp.headers_mut().insert(
                header::CONTENT_RANGE,
                hv(&format!("bytes {}-{}/{}", r.start, r.end - 1, total)),
            );
            r
        }
        RangeParse::Full => ByteRange::new(0, total),
    };
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, hv(&range.len().to_string()));
    if method == Method::HEAD {
        return resp;
    }

    // Abort once per file when drop_after_bytes is set.
    let drop_at = match b.drop_after_bytes {
        Some(limit) if !entry.dropped.swap(true, Ordering::SeqCst) => Some(limit),
        _ => None,
    };
    let state = BodyState {
        data: entry.data.clone(),
        pos: range.start,
        end: range.end,
        sent: 0,
        throttle_bps: slow_for(&entry, peer.port()).or(b.throttle_bps),
        global: b.global_bps.map(|bps| (bps, entry.pipe.clone())),
        drop_at,
        inner: inner.clone(),
    };
    *resp.body_mut() = Body::from_stream(futures::stream::unfold(state, next_chunk));
    resp
}

/// `Some(bps)` while `port` is one of the first N connections of a `slow_connections` file.
fn slow_for(entry: &FileEntry, port: u16) -> Option<u64> {
    let (count, bps) = entry.behavior.slow_connections?;
    let mut seen = entry.conns.lock().unwrap_or_else(|e| e.into_inner());
    let idx = match seen.iter().position(|p| *p == port) {
        Some(i) => i,
        None => {
            seen.push(port);
            seen.len() - 1
        }
    };
    (idx < count).then_some(bps)
}

struct BodyState {
    data: Arc<Vec<u8>>,
    pos: u64,
    end: u64,
    sent: u64,
    throttle_bps: Option<u64>,
    global: Option<(u64, Arc<Mutex<Instant>>)>,
    drop_at: Option<u64>,
    inner: Arc<Inner>,
}

async fn next_chunk(mut st: BodyState) -> Option<(Result<Bytes, io::Error>, BodyState)> {
    if st.pos >= st.end {
        return None;
    }
    let mut n = (st.end - st.pos).min(CHUNK as u64);
    if let Some(limit) = st.drop_at {
        if st.sent >= limit {
            st.pos = st.end;
            // Let already-written bytes reach the client before the connection is aborted.
            tokio::time::sleep(Duration::from_millis(30)).await;
            return Some((Err(io::Error::other("injected connection drop")), st));
        }
        n = n.min(limit - st.sent);
    }
    if let Some(bps) = st.throttle_bps.filter(|b| *b > 0) {
        tokio::time::sleep(Duration::from_secs_f64(n as f64 / bps as f64)).await;
    }
    if let Some((bps, pipe)) = st.global.as_ref().filter(|(b, _)| *b > 0) {
        let until = {
            let mut next = pipe.lock().unwrap_or_else(|e| e.into_inner());
            let start = (*next).max(Instant::now());
            *next = start + Duration::from_secs_f64(n as f64 / *bps as f64);
            *next
        };
        tokio::time::sleep_until(until.into()).await;
    }
    let chunk = Bytes::copy_from_slice(&st.data[st.pos as usize..(st.pos + n) as usize]);
    st.pos += n;
    st.sent += n;
    st.inner.bytes_served.fetch_add(n, Ordering::SeqCst);
    Some((Ok(chunk), st))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::pseudo_random;

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    async fn server_with(data: Vec<u8>, b: Behavior) -> TestServer {
        let s = TestServer::start().await;
        s.add_file("/f.bin", data, b);
        s
    }

    #[tokio::test]
    async fn range_returns_206_with_matching_slice() {
        let data = pseudo_random(1, 10_000);
        let s = server_with(data.clone(), Behavior::default()).await;
        let r = client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=100-199")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 206);
        assert_eq!(r.headers()["content-range"], "bytes 100-199/10000");
        assert_eq!(r.headers()["accept-ranges"], "bytes");
        assert_eq!(&r.bytes().await.unwrap()[..], &data[100..200]);
    }

    #[tokio::test]
    async fn suffix_and_open_ended_ranges() {
        let data = pseudo_random(2, 5_000);
        let s = server_with(data.clone(), Behavior::default()).await;
        let r = client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=-50")
            .send()
            .await
            .unwrap();
        assert_eq!(&r.bytes().await.unwrap()[..], &data[4950..]);
        let r = client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=4990-")
            .send()
            .await
            .unwrap();
        assert_eq!(&r.bytes().await.unwrap()[..], &data[4990..]);
    }

    #[tokio::test]
    async fn ranges_disabled_gives_200_full_body() {
        let data = pseudo_random(3, 3_000);
        let s = server_with(
            data.clone(),
            Behavior {
                ranges: false,
                ..Behavior::default()
            },
        )
        .await;
        let r = client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=0-9")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert!(r.headers().get("accept-ranges").is_none());
        assert_eq!(&r.bytes().await.unwrap()[..], &data[..]);
    }

    #[tokio::test]
    async fn out_of_range_gives_416() {
        let s = server_with(vec![0; 100], Behavior::default()).await;
        let r = client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=500-600")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 416);
        assert_eq!(r.headers()["content-range"], "bytes */100");
    }

    #[tokio::test]
    async fn if_range_mismatch_gives_200_and_match_gives_206() {
        let b = Behavior {
            etag: Some("\"v1\"".into()),
            ..Behavior::default()
        };
        let s = server_with(vec![9; 1000], b).await;
        let r = client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=0-9")
            .header("If-Range", "\"stale\"")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.bytes().await.unwrap().len(), 1000);
        let r = client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=0-9")
            .header("If-Range", "\"v1\"")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 206);
    }

    #[tokio::test]
    async fn fail_first_counts_requests() {
        let b = Behavior {
            fail_first: Some((2, 503)),
            ..Behavior::default()
        };
        let s = server_with(vec![1; 10], b).await;
        let c = client();
        assert_eq!(c.get(s.url("/f.bin")).send().await.unwrap().status(), 503);
        assert_eq!(c.get(s.url("/f.bin")).send().await.unwrap().status(), 503);
        assert_eq!(c.get(s.url("/f.bin")).send().await.unwrap().status(), 200);
        assert_eq!(s.requests_for("/f.bin").len(), 3);
    }

    #[tokio::test]
    async fn drop_after_bytes_truncates_once() {
        let data = pseudo_random(4, 100_000);
        let b = Behavior {
            drop_after_bytes: Some(20_000),
            ..Behavior::default()
        };
        let s = server_with(data.clone(), b).await;
        let c = client();
        let cut_short = match c.get(s.url("/f.bin")).send().await {
            Err(_) => true,
            Ok(first) => first.bytes().await.is_err(),
        };
        assert!(cut_short, "first response must be cut short");
        let second = c.get(s.url("/f.bin")).send().await.unwrap();
        assert_eq!(&second.bytes().await.unwrap()[..], &data[..]);
    }

    #[tokio::test]
    async fn etag_changes_after_n_requests() {
        let b = Behavior {
            etag: Some("\"v1\"".into()),
            change_etag_after_requests: Some(1),
            ..Behavior::default()
        };
        let s = server_with(vec![0; 10], b).await;
        let c = client();
        assert_eq!(
            c.get(s.url("/f.bin")).send().await.unwrap().headers()["etag"],
            "\"v1\""
        );
        assert_ne!(
            c.get(s.url("/f.bin")).send().await.unwrap().headers()["etag"],
            "\"v1\""
        );
    }

    #[tokio::test]
    async fn request_log_records_headers() {
        let s = server_with(vec![0; 100], Behavior::default()).await;
        client()
            .get(s.url("/f.bin"))
            .header("Range", "bytes=0-9")
            .header("If-Range", "\"x\"")
            .header("Accept-Encoding", "identity")
            .send()
            .await
            .unwrap();
        let log = s.requests_for("/f.bin");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].method, "GET");
        assert_eq!(log[0].range.as_deref(), Some("bytes=0-9"));
        assert_eq!(log[0].if_range.as_deref(), Some("\"x\""));
        assert_eq!(log[0].accept_encoding.as_deref(), Some("identity"));
    }

    #[tokio::test]
    async fn head_has_length_and_no_body_and_unknown_is_404() {
        let s = server_with(vec![0; 777], Behavior::default()).await;
        let c = client();
        let r = c.head(s.url("/f.bin")).send().await.unwrap();
        assert_eq!(r.headers()["content-length"], "777");
        assert!(r.bytes().await.unwrap().is_empty());
        assert_eq!(c.get(s.url("/nope")).send().await.unwrap().status(), 404);
    }

    #[tokio::test]
    async fn throttle_slows_the_body_and_bytes_served_counts() {
        let b = Behavior {
            throttle_bps: Some(160 * 1024),
            ..Behavior::default()
        };
        let s = server_with(vec![0; 32 * 1024], b).await;
        let t = Instant::now();
        let body = client()
            .get(s.url("/f.bin"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(body.len(), 32 * 1024);
        assert!(
            t.elapsed() >= Duration::from_millis(150),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(s.bytes_served(), 32 * 1024);
    }

    #[tokio::test]
    async fn latency_delays_responses() {
        let b = Behavior {
            latency: Duration::from_millis(80),
            ..Behavior::default()
        };
        let s = server_with(vec![0; 10], b).await;
        let t = Instant::now();
        client().get(s.url("/f.bin")).send().await.unwrap();
        assert!(t.elapsed() >= Duration::from_millis(70));
    }

    #[tokio::test]
    async fn slow_range_start_delays_only_high_offsets() {
        let b = Behavior {
            slow_range_start: Some((500, Duration::from_millis(120))),
            ..Behavior::default()
        };
        let s = server_with(vec![0; 1000], b).await;
        let c = client();
        let t = Instant::now();
        c.get(s.url("/f.bin"))
            .header("Range", "bytes=0-9")
            .send()
            .await
            .unwrap();
        assert!(t.elapsed() < Duration::from_millis(100));
        let t = Instant::now();
        c.get(s.url("/f.bin"))
            .header("Range", "bytes=600-609")
            .send()
            .await
            .unwrap();
        assert!(t.elapsed() >= Duration::from_millis(100));
    }
}
