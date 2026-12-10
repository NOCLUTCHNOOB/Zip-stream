//! `HttpSource`: a validating `RangeSource` over `reqwest`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use reqwest::header::{HeaderMap, CONTENT_ENCODING, CONTENT_RANGE, IF_RANGE, RANGE, RETRY_AFTER};
use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Error, RangeCtl, RangeSource, Result, SourceIdentity,
};

use crate::control::{is_web_page, Fingerprint, LinkControl, LinkState};
use crate::header::{parse_content_range, range_header};
use crate::rate::RateLimiter;
use crate::retry::{retry_with, RetryPolicy};

pub(crate) fn map_reqwest(e: reqwest::Error) -> Error {
    Error::Network(e.without_url().to_string())
}

pub struct HttpSource {
    client: reqwest::Client,
    /// The current address, pause and the like.
    control: Arc<LinkControl>,
    identity: SourceIdentity,
    cfg: Config,
    cancel: CancellationToken,
    policy: RetryPolicy,
    /// Last `Retry-After` seen, in milliseconds (0 = none).
    retry_after_ms: Arc<AtomicU64>,
    throttle_events: AtomicU64,
    received: AtomicU64,
    /// The speed limit shared by the whole process, if one is set.
    limiter: Option<Arc<RateLimiter>>,
}

impl HttpSource {
    pub fn new(
        client: reqwest::Client,
        url: reqwest::Url,
        identity: SourceIdentity,
        cfg: Config,
        cancel: CancellationToken,
    ) -> Self {
        let cfg_rate = cfg.max_rate;
        let control = Arc::new(LinkControl::new(
            client.clone(),
            url,
            identity.clone(),
            &cfg,
        ));
        Self {
            client,
            control,
            identity,
            cfg,
            cancel,
            policy: RetryPolicy::default(),
            retry_after_ms: Arc::new(AtomicU64::new(0)),
            throttle_events: AtomicU64::new(0),
            received: AtomicU64::new(0),
            limiter: crate::rate::shared(cfg_rate),
        }
    }

    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Pause, resume and link replacement, usable from outside while the source is read.
    pub fn control(&self) -> Arc<LinkControl> {
        self.control.clone()
    }

    /// Carries on from resume data written while reading `then`, through this source's
    /// link, if it serves the same file (`RemoteChanged` if not).
    pub async fn continue_from(&mut self, then: &Fingerprint) -> Result<()> {
        self.control.take_over(then).await?;
        self.identity.etag.clone_from(&then.etag);
        self.identity.last_modified.clone_from(&then.last_modified);
        Ok(())
    }

    fn note_throttle(&self, e: &Error) {
        let slow = match e {
            Error::HttpStatus(c) => matches!(c, 429 | 503),
            Error::Network(m) => m.contains("timeout") || m.contains("stalled"),
            _ => false,
        };
        if slow {
            self.throttle_events.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn hint(&self) -> Option<Duration> {
        match self.retry_after_ms.swap(0, Ordering::SeqCst) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }

    fn note_retry_after(&self, headers: &HeaderMap) {
        let secs = headers
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        if let Some(s) = secs {
            self.retry_after_ms
                .store(s.saturating_mul(1000), Ordering::SeqCst);
        }
    }

    /// Sends a request and waits for the response headers, honouring timeout and cancel.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        tokio::select! {
            _ = self.cancel.cancelled() => Err(Error::Cancelled),
            r = tokio::time::timeout(self.cfg.request_timeout, req.send()) => match r {
                Err(_) => Err(Error::Network("request timeout".into())),
                Ok(Err(e)) => Err(map_reqwest(e)),
                Ok(Ok(resp)) => Ok(resp),
            },
        }
    }

    pub(crate) fn check_encoding(headers: &HeaderMap) -> Result<()> {
        match headers.get(CONTENT_ENCODING).and_then(|v| v.to_str().ok()) {
            None => Ok(()),
            Some(v) if v.trim().eq_ignore_ascii_case("identity") => Ok(()),
            Some(_) => Err(Error::Unsupported(
                "content-encoding on range response".into(),
            )),
        }
    }

    /// Reads exactly `expected_len` bytes, applying the stall timeout to every chunk.
    async fn read_body(
        &self,
        resp: reqwest::Response,
        expected_len: u64,
        ctl: Option<&RangeCtl>,
    ) -> Result<Bytes> {
        let mut stream = Box::pin(resp.bytes_stream());
        let mut buf = BytesMut::with_capacity(expected_len.min(16 * 1024 * 1024) as usize);
        loop {
            self.control.unpaused(&self.cancel).await?;
            let next = tokio::select! {
                _ = self.cancel.cancelled() => return Err(Error::Cancelled),
                r = tokio::time::timeout(self.cfg.stall_timeout, stream.next()) => r,
            };
            match next {
                Err(_) => return Err(Error::Network("stalled".into())),
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(map_reqwest(e)),
                Ok(Some(Ok(chunk))) => {
                    self.received
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    self.control.arrived(chunk.len() as u64);
                    if let Some(l) = &self.limiter {
                        l.pace(chunk.len(), &self.cancel).await?;
                    }
                    if buf.len() as u64 + chunk.len() as u64 > expected_len {
                        return Err(Error::Network("body longer than requested range".into()));
                    }
                    buf.extend_from_slice(&chunk);
                    if let Some(c) = ctl {
                        c.received.store(buf.len() as u64, Ordering::SeqCst);
                        if c.reached() {
                            // Cut short by the scheduler: dropping `stream` closes the request.
                            return Ok(buf.freeze());
                        }
                    }
                }
            }
        }
        if buf.len() as u64 != expected_len {
            return Err(Error::Network("short body".into()));
        }
        Ok(buf.freeze())
    }

    /// One attempt at a ranged GET, with every response check from the plan.
    async fn fetch_once(
        &self,
        header_value: &str,
        expected: ByteRange,
        ctl: Option<&RangeCtl>,
    ) -> Result<Bytes> {
        self.control.ready(&self.cancel).await?;
        let (url, validator) = self.control.target();
        let validator = validator.as_deref();
        let mut req = self.client.get(url).header(RANGE, header_value);
        if let Some(v) = validator {
            req = req.header(IF_RANGE, v);
        }
        let resp = self.send(req).await?;
        match resp.status().as_u16() {
            206 => {}
            // A 200 means the validator failed (file changed) or ranges are not honoured.
            200 if is_web_page(&resp) && self.control.holds() => {
                return Err(Error::HttpStatus(410))
            }
            200 => {
                return Err(if validator.is_some() {
                    Error::RemoteChanged
                } else {
                    Error::RangeUnsupported
                })
            }
            code => {
                if code == 429 || code == 503 {
                    self.note_retry_after(resp.headers());
                }
                return Err(Error::HttpStatus(code));
            }
        }
        Self::check_encoding(resp.headers())?;
        // A server that ignores If-Range may still tell us the object changed.
        if let (Some(want), Some(got)) = (
            validator,
            resp.headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok()),
        ) {
            if got.trim_start_matches("W/") != want.trim_start_matches("W/") {
                return Err(Error::RemoteChanged);
            }
        }
        let cr = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
            .ok_or_else(|| Error::Network("missing or invalid content-range".into()))?;
        if cr.start != Some(expected.start) || cr.end_inclusive != Some(expected.end - 1) {
            return Err(Error::Network("bad content-range".into()));
        }
        if matches!(cr.total, Some(t) if t != self.identity.total_len) {
            return Err(Error::RemoteChanged);
        }
        if let Some(c) = ctl {
            c.received.store(0, Ordering::SeqCst); // a retry starts from scratch
        }
        self.read_body(resp, expected.len(), ctl).await
    }

    async fn fetch(
        &self,
        header_value: String,
        expected: ByteRange,
        ctl: Option<&RangeCtl>,
    ) -> Result<Bytes> {
        loop {
            self.control.ready(&self.cancel).await?;
            let generation = self.control.generation();
            let result = retry_with(
                &self.cfg,
                &self.policy,
                &self.cancel,
                &|| self.hint(),
                || async {
                    let r = self.fetch_once(&header_value, expected, ctl).await;
                    if let Err(e) = &r {
                        self.note_throttle(e);
                    }
                    r
                },
            )
            .await;
            match result {
                Ok(data) => {
                    self.control.fetched(expected.start, &data);
                    return Ok(data);
                }
                Err(e) => self.control.failed(e, generation).await?,
            }
        }
    }
}

#[async_trait::async_trait]
impl RangeSource for HttpSource {
    fn identity(&self) -> &SourceIdentity {
        &self.identity
    }

    async fn read_range(&self, range: ByteRange) -> Result<Bytes> {
        if range.is_empty() {
            return Ok(Bytes::new());
        }
        self.fetch(range_header(range), range, None).await
    }

    async fn read_range_ctl(&self, range: ByteRange, ctl: Arc<RangeCtl>) -> Result<Bytes> {
        if range.is_empty() {
            return Ok(Bytes::new());
        }
        self.fetch(range_header(range), range, Some(&ctl)).await
    }

    async fn read_suffix(&self, n: u64) -> Result<Bytes> {
        let total = self.identity.total_len;
        let n = n.min(total);
        if n == 0 {
            return Ok(Bytes::new());
        }
        // The size is known from the probe, so ask for the explicit range: some object stores
        // (seen on GitHub release assets) answer `bytes=-N` with 501.
        let range = ByteRange::new(total - n, total);
        self.fetch(range_header(range), range, None).await
    }

    fn throttle_events(&self) -> u64 {
        self.throttle_events.load(Ordering::SeqCst)
    }

    fn bytes_received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    fn held(&self) -> bool {
        self.control.state() != LinkState::Running
    }

    async fn open_full_stream(&self) -> Result<ByteStream> {
        let resp = retry_with(
            &self.cfg,
            &self.policy,
            &self.cancel,
            &|| self.hint(),
            || async {
                let resp = self.send(self.client.get(self.control.target().0)).await?;
                match resp.status().as_u16() {
                    200 => Ok(resp),
                    code => {
                        if code == 429 || code == 503 {
                            self.note_retry_after(resp.headers());
                        }
                        Err(Error::HttpStatus(code))
                    }
                }
            },
        )
        .await?;
        Self::check_encoding(resp.headers())?;
        let total = self.identity.total_len;
        if matches!(resp.content_length(), Some(cl) if total != 0 && cl != total) {
            return Err(Error::RemoteChanged);
        }
        Ok(body_stream(
            resp,
            self.cfg.stall_timeout,
            self.cancel.clone(),
            self.limiter.clone(),
        ))
    }
}

/// Turns a response body into a `ByteStream` with a per-chunk stall timeout and cancellation.
pub(crate) fn body_stream(
    resp: reqwest::Response,
    stall: Duration,
    cancel: CancellationToken,
    limiter: Option<Arc<RateLimiter>>,
) -> ByteStream {
    let stream = Box::pin(resp.bytes_stream());
    Box::pin(
        futures::stream::unfold((stream, false), move |(mut s, done)| {
            let cancel = cancel.clone();
            let limiter = limiter.clone();
            async move {
                if done {
                    return None;
                }
                let item: Result<Bytes> = tokio::select! {
                    _ = cancel.cancelled() => Err(Error::Cancelled),
                    r = tokio::time::timeout(stall, s.next()) => match r {
                        Err(_) => Err(Error::Network("stalled".into())),
                        Ok(None) => return None,
                        Ok(Some(Err(e))) => Err(map_reqwest(e)),
                        Ok(Some(Ok(b))) => Ok(b),
                    },
                };
                let item = match (item, &limiter) {
                    (Ok(b), Some(l)) => l.pace(b.len(), &cancel).await.map(|()| b),
                    (other, _) => other,
                };
                let stop = item.is_err();
                Some((item, (s, stop)))
            }
        })
        .fuse(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{build_client_with, ClientOptions};
    use futures::StreamExt;
    use zs_testkit::fixtures::pseudo_random;
    use zs_testkit::{Behavior, TestServer};

    fn fast() -> RetryPolicy {
        RetryPolicy {
            base: Duration::from_millis(1),
            cap: Duration::from_millis(5),
            max_retry_after: Duration::from_millis(100),
        }
    }

    fn make(server: &TestServer, total: u64, etag: Option<&str>, cfg: Config) -> HttpSource {
        let client = build_client_with(
            &cfg,
            ClientOptions {
                force_http1: false,
                no_proxy: true,
            },
        )
        .unwrap();
        let identity = SourceIdentity {
            total_len: total,
            etag: etag.map(str::to_string),
            last_modified: None,
            accepts_ranges: true,
        };
        HttpSource::new(
            client,
            reqwest::Url::parse(&server.url("/f.bin")).unwrap(),
            identity,
            cfg,
            CancellationToken::new(),
        )
        .with_retry_policy(fast())
    }

    async fn setup(len: usize, b: Behavior) -> (TestServer, Vec<u8>) {
        let data = pseudo_random(42, len);
        let s = TestServer::start().await;
        s.add_file("/f.bin", data.clone(), b);
        (s, data)
    }

    #[tokio::test]
    async fn exact_bytes_for_middle_first_and_last() {
        let (s, data) = setup(10_000, Behavior::default()).await;
        let src = make(&s, 10_000, None, Config::default());
        assert_eq!(
            &src.read_range(ByteRange::new(100, 400)).await.unwrap()[..],
            &data[100..400]
        );
        assert_eq!(
            &src.read_range(ByteRange::new(0, 1)).await.unwrap()[..],
            &data[0..1]
        );
        assert_eq!(
            &src.read_range(ByteRange::new(9_999, 10_000)).await.unwrap()[..],
            &data[9_999..]
        );
        assert!(src
            .read_range(ByteRange::new(5, 5))
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn suffix_and_clamped_suffix() {
        let (s, data) = setup(10_000, Behavior::default()).await;
        let src = make(&s, 10_000, None, Config::default());
        assert_eq!(&src.read_suffix(100).await.unwrap()[..], &data[9_900..]);
        assert_eq!(&src.read_suffix(1_000_000).await.unwrap()[..], &data[..]);
        assert!(src.read_suffix(0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn retries_503_then_succeeds() {
        let b = Behavior {
            fail_first: Some((2, 503)),
            ..Behavior::default()
        };
        let (s, data) = setup(1_000, b).await;
        let src = make(&s, 1_000, None, Config::default());
        assert_eq!(
            &src.read_range(ByteRange::new(0, 1_000)).await.unwrap()[..],
            &data[..]
        );
        assert_eq!(s.requests_for("/f.bin").len(), 3);
    }

    #[tokio::test]
    async fn not_found_is_not_retried() {
        let s = TestServer::start().await; // no file registered
        let src = make(&s, 100, None, Config::default());
        let e = src.read_range(ByteRange::new(0, 10)).await.unwrap_err();
        assert!(matches!(e, Error::HttpStatus(404)), "{e:?}");
        assert_eq!(s.requests().len(), 1);
    }

    #[tokio::test]
    async fn unsatisfiable_maps_to_416() {
        let (s, _) = setup(100, Behavior::default()).await;
        let src = make(&s, 1_000, None, Config::default()); // identity claims a bigger file
        let e = src.read_range(ByteRange::new(500, 600)).await.unwrap_err();
        assert!(matches!(e, Error::HttpStatus(416)), "{e:?}");
        assert_eq!(s.requests().len(), 1);
    }

    #[tokio::test]
    async fn etag_change_gives_remote_changed() {
        let b = Behavior {
            etag: Some("\"v1\"".into()),
            change_etag_after_requests: Some(1),
            ..Behavior::default()
        };
        let (s, _) = setup(1_000, b).await;
        let src = make(&s, 1_000, Some("\"v1\""), Config::default());
        src.read_range(ByteRange::new(0, 100)).await.unwrap();
        let e = src.read_range(ByteRange::new(100, 200)).await.unwrap_err();
        assert!(matches!(e, Error::RemoteChanged), "{e:?}");
    }

    #[tokio::test]
    async fn ranges_disabled_gives_range_unsupported() {
        let (s, _) = setup(
            1_000,
            Behavior {
                ranges: false,
                ..Behavior::default()
            },
        )
        .await;
        let src = make(&s, 1_000, None, Config::default());
        let e = src.read_range(ByteRange::new(0, 10)).await.unwrap_err();
        assert!(matches!(e, Error::RangeUnsupported), "{e:?}");
    }

    #[tokio::test]
    async fn mid_body_drop_is_retried() {
        let b = Behavior {
            drop_after_bytes: Some(20_000),
            ..Behavior::default()
        };
        let (s, data) = setup(100_000, b).await;
        let src = make(&s, 100_000, None, Config::default());
        let got = src.read_range(ByteRange::new(0, 100_000)).await.unwrap();
        assert_eq!(&got[..], &data[..]);
        assert_eq!(s.requests_for("/f.bin").len(), 2);
    }

    #[tokio::test]
    async fn stall_times_out_retries_then_fails_with_network() {
        let b = Behavior {
            throttle_bps: Some(100),
            ..Behavior::default()
        };
        let (s, _) = setup(1_000, b).await;
        let cfg = Config {
            retries: 1,
            request_timeout: Duration::from_millis(400),
            stall_timeout: Duration::from_millis(300),
            ..Config::default()
        };
        let src = make(&s, 1_000, None, cfg);
        let e = src.read_range(ByteRange::new(0, 1_000)).await.unwrap_err();
        assert!(matches!(e, Error::Network(_)), "{e:?}");
        assert_eq!(s.requests_for("/f.bin").len(), 2);
    }

    #[tokio::test]
    async fn sends_identity_encoding_and_if_range() {
        let b = Behavior {
            etag: Some("\"v1\"".into()),
            ..Behavior::default()
        };
        let (s, _) = setup(1_000, b).await;
        let src = make(&s, 1_000, Some("\"v1\""), Config::default());
        src.read_range(ByteRange::new(0, 10)).await.unwrap();
        let log = s.requests_for("/f.bin");
        assert_eq!(log[0].accept_encoding.as_deref(), Some("identity"));
        assert_eq!(log[0].if_range.as_deref(), Some("\"v1\""));
        assert_eq!(log[0].range.as_deref(), Some("bytes=0-9"));
    }

    #[tokio::test]
    async fn total_mismatch_in_content_range_is_remote_changed() {
        let (s, _) = setup(1_000, Behavior::default()).await;
        let src = make(&s, 5_000, None, Config::default()); // identity disagrees with server
        let e = src.read_range(ByteRange::new(0, 100)).await.unwrap_err();
        assert!(matches!(e, Error::RemoteChanged), "{e:?}");
    }

    #[tokio::test]
    async fn full_stream_returns_whole_body() {
        let (s, data) = setup(
            50_000,
            Behavior {
                ranges: false,
                ..Behavior::default()
            },
        )
        .await;
        let src = make(&s, 50_000, None, Config::default());
        let mut stream = src.open_full_stream().await.unwrap();
        let mut got = Vec::new();
        while let Some(c) = stream.next().await {
            got.extend_from_slice(&c.unwrap());
        }
        assert_eq!(got, data);
        assert_eq!(s.requests_for("/f.bin")[0].range, None);
    }

    #[tokio::test]
    async fn cancel_aborts_in_flight_request() {
        let b = Behavior {
            latency: Duration::from_secs(5),
            ..Behavior::default()
        };
        let (s, _) = setup(1_000, b).await;
        let src = make(&s, 1_000, None, Config::default());
        let token = src.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        });
        let e = src.read_range(ByteRange::new(0, 10)).await.unwrap_err();
        assert!(matches!(e, Error::Cancelled), "{e:?}");
    }

    #[tokio::test]
    async fn status_429_is_retried() {
        let b = Behavior {
            fail_first: Some((1, 429)),
            ..Behavior::default()
        };
        let (s, data) = setup(500, b).await;
        let src = make(&s, 500, None, Config::default());
        assert_eq!(
            &src.read_range(ByteRange::new(0, 500)).await.unwrap()[..],
            &data[..]
        );
        assert_eq!(s.requests_for("/f.bin").len(), 2);
    }

    #[tokio::test]
    async fn a_speed_limit_slows_reads_and_leaves_the_bytes_alone() {
        let (s, data) = setup(600_000, Behavior::default()).await;
        let cfg = Config {
            max_rate: 300_000,
            ..Config::default()
        };
        let src = make(&s, 600_000, None, cfg);
        let t = std::time::Instant::now();
        let got = src.read_range(ByteRange::new(0, 600_000)).await.unwrap();
        let took = t.elapsed();
        assert_eq!(&got[..], &data[..]);
        // 600 kB at 300 kB/s: about two seconds, less the first chunk that goes at once.
        assert!(took >= Duration::from_millis(1200), "{took:?}");
        assert!(took < Duration::from_secs(8), "{took:?}");
    }
}
