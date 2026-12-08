//! Live control of a ranged source: pause and resume, wait instead of failing when the link
//! expires or the network drops, and take a new link for the same file.
//!
//! Nothing here restarts anything: requests simply wait, so every reader keeps its place,
//! also in the middle of a file.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, RANGE};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, Result, SourceIdentity};

use crate::header::parse_content_range;
use crate::source::map_reqwest;

/// How much of a fetched range is remembered to recognise the file again.
const SAMPLE_BYTES: usize = 64 * 1024;
/// The first fetches describe the file (headers, a zip's directory): all are remembered.
const FIRST_SAMPLES: u64 = 8;
/// After that, one for each of this many equal parts of the file.
const PARTS: u64 = 32;
const RETRY_OFFLINE: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Running,
    Paused,
    /// The server stopped accepting the link: a new one is needed.
    Expired,
    /// The server cannot be reached; it is tried again by itself.
    Offline,
}

struct Target {
    /// What the user gave: it may redirect to a fresh `url` when `url` expires.
    original: Url,
    url: Url,
    /// Strong ETag of `url`, sent as `If-Range`.
    validator: Option<String>,
    /// Counts changes, so that a late failure of an old request changes nothing.
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    start: u64,
    len: usize,
    crc: u32,
}

/// What is known about the file behind resume data on disk, to be kept beside it and given
/// to [`crate::HttpSource::continue_from`] when carrying on with another link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub total_len: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    samples: Vec<Sample>,
}

#[derive(Default)]
struct Samples {
    first: Vec<Sample>,
    parts: BTreeMap<u64, Sample>,
}

impl Samples {
    fn all(&self) -> Vec<Sample> {
        self.first
            .iter()
            .chain(self.parts.values())
            .copied()
            .collect()
    }

    fn add(&mut self, sample: Sample, first: bool, total_len: u64) {
        if first && (self.first.len() as u64) < FIRST_SAMPLES {
            self.first.push(sample);
        } else {
            let part = u128::from(sample.start) * u128::from(PARTS) / u128::from(total_len.max(1));
            self.parts.entry(part as u64).or_insert(sample);
        }
    }
}

pub struct LinkControl {
    client: reqwest::Client,
    /// The file as first seen: what resume data on disk describes.
    identity: Mutex<SourceIdentity>,
    request_timeout: Duration,
    target: Mutex<Target>,
    state: watch::Sender<LinkState>,
    /// Wait on expiry and network failures instead of returning them.
    hold: AtomicBool,
    /// An automatic refresh was tried and nothing has been fetched since.
    refreshed: AtomicBool,
    refreshing: tokio::sync::Mutex<()>,
    retry_offline_ms: AtomicU64,
    fetches: AtomicU64,
    received: AtomicU64,
    samples: Mutex<Samples>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn header(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<&str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

/// Some sites answer an expired link with a web page instead of an error code.
pub(crate) fn is_web_page(resp: &reqwest::Response) -> bool {
    header(resp, CONTENT_TYPE).is_some_and(|t| t.starts_with("text/html"))
}

impl LinkControl {
    pub(crate) fn new(
        client: reqwest::Client,
        url: Url,
        identity: SourceIdentity,
        cfg: &Config,
    ) -> Self {
        Self {
            client,
            request_timeout: cfg.request_timeout,
            target: Mutex::new(Target {
                original: url.clone(),
                url,
                validator: identity.etag.clone(),
                generation: 0,
            }),
            identity: Mutex::new(identity),
            state: watch::Sender::new(LinkState::Running),
            hold: AtomicBool::new(false),
            refreshed: AtomicBool::new(false),
            refreshing: tokio::sync::Mutex::new(()),
            retry_offline_ms: AtomicU64::new(RETRY_OFFLINE.as_millis() as u64),
            fetches: AtomicU64::new(0),
            received: AtomicU64::new(0),
            samples: Mutex::default(),
        }
    }

    pub(crate) fn set_original(&self, url: Url) {
        locked(&self.target).original = url;
    }

    pub fn state(&self) -> LinkState {
        *self.state.borrow()
    }

    /// From now on an expired link or a lost connection waits (see [`LinkState`]) instead
    /// of ending the run. For front ends that can show it and offer a way out.
    pub fn hold_on_failure(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    pub(crate) fn holds(&self) -> bool {
        self.hold.load(Ordering::SeqCst)
    }

    /// How long to wait before trying an unreachable server again.
    pub fn set_offline_retry(&self, every: Duration) {
        self.retry_offline_ms
            .store(every.as_millis().max(1) as u64, Ordering::SeqCst);
    }

    pub fn pause(&self) {
        self.state.send_if_modified(|s| {
            let pausable = matches!(*s, LinkState::Running | LinkState::Offline);
            if pausable {
                *s = LinkState::Paused;
            }
            pausable
        });
    }

    pub fn resume(&self) {
        let mut target = locked(&self.target);
        target.generation += 1;
        self.state.send_replace(LinkState::Running);
    }

    /// Switches to `url` and carries on, if it leads to the same file. Otherwise nothing
    /// changes: `RemoteChanged` for a different file, `HttpStatus` for a dead link.
    pub async fn replace(&self, url: Url) -> Result<()> {
        let (fresh, validator) = self.check(&url).await?;
        let mut target = locked(&self.target);
        target.original = url;
        target.url = fresh;
        target.validator = validator;
        target.generation += 1;
        self.refreshed.store(false, Ordering::SeqCst);
        self.state.send_replace(LinkState::Running);
        Ok(())
    }

    pub(crate) fn target(&self) -> (Url, Option<String>) {
        let t = locked(&self.target);
        (t.url.clone(), t.validator.clone())
    }

    pub(crate) fn generation(&self) -> u64 {
        locked(&self.target).generation
    }

    /// Returns once a request may be made.
    pub(crate) async fn ready(&self, cancel: &CancellationToken) -> Result<()> {
        self.wait(cancel, |s| s == LinkState::Running).await
    }

    /// For a transfer already running: only Pause stops it.
    pub(crate) async fn unpaused(&self, cancel: &CancellationToken) -> Result<()> {
        self.wait(cancel, |s| s != LinkState::Paused).await
    }

    async fn wait(&self, cancel: &CancellationToken, go: fn(LinkState) -> bool) -> Result<()> {
        let mut changes = self.state.subscribe();
        loop {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let state = *changes.borrow_and_update();
            if go(state) {
                return Ok(());
            }
            let retry = Duration::from_millis(self.retry_offline_ms.load(Ordering::SeqCst));
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                _ = changes.changed() => {}
                _ = tokio::time::sleep(retry), if state == LinkState::Offline => {
                    self.state.send_if_modified(|s| {
                        let still = *s == LinkState::Offline;
                        if still {
                            *s = LinkState::Running;
                        }
                        still
                    });
                }
            }
        }
    }

    /// Bytes arrived so far, counted as they come in: for showing the speed.
    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    pub(crate) fn arrived(&self, n: u64) {
        self.received.fetch_add(n, Ordering::Relaxed);
    }

    /// Remembers a little of what was fetched.
    pub(crate) fn fetched(&self, start: u64, data: &[u8]) {
        self.refreshed.store(false, Ordering::SeqCst);
        let n = self.fetches.fetch_add(1, Ordering::SeqCst);
        if data.is_empty() {
            return;
        }
        let total_len = locked(&self.identity).total_len;
        let len = data.len().min(SAMPLE_BYTES);
        let sample = Sample {
            start,
            len,
            crc: crc32fast::hash(&data[..len]),
        };
        locked(&self.samples).add(sample, n < FIRST_SAMPLES, total_len);
    }

    pub fn fingerprint(&self) -> Fingerprint {
        let identity = locked(&self.identity).clone();
        Fingerprint {
            total_len: identity.total_len,
            etag: identity.etag,
            last_modified: identity.last_modified,
            samples: locked(&self.samples).all(),
        }
    }

    /// Takes over what an earlier run knew, if the current link serves that same file:
    /// from now on the file is described as it was then, so its resume data matches.
    pub(crate) async fn take_over(&self, then: &Fingerprint) -> Result<()> {
        let (url, etag) = self.target();
        let now = locked(&self.identity).clone();
        if then.total_len != now.total_len {
            return Err(Error::RemoteChanged);
        }
        let exact = then.etag.is_some() && then.etag == etag;
        if !exact {
            let stamps = (then.etag.as_deref(), then.last_modified.as_deref());
            let unchanged = stamps.0.is_none()
                && etag.is_none()
                && stamps.1.is_some()
                && stamps.1 == now.last_modified.as_deref();
            self.compare(&url, &then.samples, unchanged).await?;
        }
        {
            let mut identity = locked(&self.identity);
            identity.etag = then.etag.clone();
            identity.last_modified = then.last_modified.clone();
        }
        let mut samples = locked(&self.samples);
        for s in &then.samples {
            let first = samples.first.len() < FIRST_SAMPLES as usize;
            samples.add(*s, first, then.total_len);
        }
        Ok(())
    }

    /// Fails with `RemoteChanged` unless `url` serves the sampled bytes. With nothing to
    /// compare, `otherwise` decides.
    async fn compare(&self, url: &Url, samples: &[Sample], otherwise: bool) -> Result<()> {
        if samples.is_empty() && !otherwise {
            return Err(Error::RemoteChanged);
        }
        for s in samples {
            let resp = self.get(url, s.start, s.len as u64).await?;
            let body = tokio::time::timeout(self.request_timeout, resp.bytes())
                .await
                .map_err(|_| Error::Network("request timeout".into()))?
                .map_err(map_reqwest)?;
            if body.len() != s.len || crc32fast::hash(&body) != s.crc {
                return Err(Error::RemoteChanged);
            }
        }
        Ok(())
    }

    /// A request for generation `generation` failed for good. `Ok` means: try it again
    /// (after [`Self::ready`]).
    pub(crate) async fn failed(&self, e: Error, generation: u64) -> Result<()> {
        if !self.hold.load(Ordering::SeqCst) {
            return Err(e);
        }
        let next = match e {
            Error::HttpStatus(401 | 403 | 404 | 410) => LinkState::Expired,
            Error::HttpStatus(408 | 429 | 500 | 502 | 503 | 504) | Error::Network(_) => {
                LinkState::Offline
            }
            other => return Err(other),
        };
        if next == LinkState::Expired {
            // The link the user gave may still lead to a fresh address. One at a time.
            let _one = self.refreshing.lock().await;
            let original = {
                let t = locked(&self.target);
                if t.generation != generation {
                    return Ok(());
                }
                t.original.clone()
            };
            if !self.refreshed.swap(true, Ordering::SeqCst) {
                if let Ok((url, validator)) = self.check(&original).await {
                    let mut t = locked(&self.target);
                    if t.generation == generation {
                        t.url = url;
                        t.validator = validator;
                        t.generation += 1;
                    }
                    return Ok(());
                }
            }
        }
        // Under the lock: a link replaced just now must not be declared dead.
        let target = locked(&self.target);
        if target.generation == generation {
            self.state.send_if_modified(|s| {
                // The user's Pause stays, unless the link is what needs attention.
                let change = *s != next && (*s != LinkState::Paused || next == LinkState::Expired);
                if change {
                    *s = next;
                }
                change
            });
        }
        Ok(())
    }

    async fn get(&self, url: &Url, start: u64, len: u64) -> Result<reqwest::Response> {
        let request = self
            .client
            .get(url.clone())
            .header(RANGE, format!("bytes={start}-{}", start + len - 1));
        let resp = tokio::time::timeout(self.request_timeout, request.send())
            .await
            .map_err(|_| Error::Network("request timeout".into()))?
            .map_err(map_reqwest)?;
        match resp.status().as_u16() {
            206 => {}
            200 if is_web_page(&resp) => return Err(Error::HttpStatus(410)),
            200 => return Err(Error::RangeUnsupported),
            code => return Err(Error::HttpStatus(code)),
        }
        let total = header(&resp, CONTENT_RANGE)
            .and_then(parse_content_range)
            .and_then(|c| c.total);
        if total != Some(locked(&self.identity).total_len) {
            return Err(Error::RemoteChanged);
        }
        Ok(resp)
    }

    /// Whether `url` serves the same file; its final address and validator if so.
    async fn check(&self, url: &Url) -> Result<(Url, Option<String>)> {
        let resp = self.get(url, 0, 1).await?;
        let fresh = resp.url().clone();
        let etag = header(&resp, ETAG)
            .filter(|v| !v.trim_start().starts_with("W/"))
            .map(str::to_string);
        let resp_modified = resp;
        // Only an identical strong ETag is proof by itself. Dates and sizes repeat, and
        // mirrors stamp the same file differently: compare what was fetched.
        let identity = locked(&self.identity).clone();
        let exact = identity.etag.is_some() && identity.etag == etag;
        if !exact {
            let unchanged = identity.etag.is_none()
                && etag.is_none()
                && identity.last_modified.is_some()
                && identity.last_modified.as_deref() == header(&resp_modified, LAST_MODIFIED);
            let samples = locked(&self.samples).all();
            self.compare(&fresh, &samples, unchanged).await?;
        }
        Ok((fresh, etag))
    }
}
