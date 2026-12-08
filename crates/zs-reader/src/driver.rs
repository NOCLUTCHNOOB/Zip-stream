//! Workers, hedging and the consumer side of the reader.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use zs_core::{ByteRange, Config, Error, RangeCtl, RangeSource, Result};

use crate::controller::{Controller, Sample};
use crate::gate::ConnectionGate;
use crate::steal::{pick_hedge, pick_steal};
use crate::window::{Next, Window};

#[derive(Clone, Debug)]
pub struct ReaderParams {
    pub range: ByteRange,
    pub block_size: u64,
    /// `max(2, window_bytes / block_size)`.
    pub window_blocks: usize,
    /// Worker tasks, at most `cfg.connections`.
    pub workers: usize,
    /// A head block in flight this long is fetched a second time.
    pub hedge_after: Duration,
    /// `Some`: `workers` is the maximum and a controller picks how many are active.
    pub adaptive: Option<AdaptiveParams>,
    /// Let idle workers take the tail of a slow block (needs a source with `read_range_ctl`).
    pub steal: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct AdaptiveParams {
    pub start: usize,
    /// Time between controller samples.
    pub interval: Duration,
}

impl ReaderParams {
    pub fn from_config(range: ByteRange, cfg: &Config) -> Self {
        Self {
            range,
            block_size: cfg.block_size,
            window_blocks: ((cfg.window_bytes / cfg.block_size.max(1)) as usize).max(2),
            workers: cfg.connections,
            hedge_after: Duration::from_secs(3),
            steal: true,
            adaptive: cfg.adaptive_connections.then(|| AdaptiveParams {
                start: cfg.connections.min(4),
                interval: Duration::from_secs(2),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReaderStats {
    /// Peak bytes of claimed blocks (in flight or ready): the window's memory bound.
    pub peak_buffered_bytes: u64,
    /// Duplicate fetches started for a stalled head block.
    pub hedges: u64,
    /// Tails taken from slow blocks (sub-block steals).
    pub steals: u64,
    pub blocks_fetched: u64,
    /// Workers currently allowed to fetch.
    pub active_workers: usize,
    /// Largest value `active_workers` took.
    pub peak_active_workers: usize,
}

struct Shared {
    window: Mutex<Window>,
    /// Wakes idle workers (`notify_waiters`, always used with `enable()` first).
    work: Notify,
    /// Wakes the consumer (`notify_one` stores a permit, so no wake-up is lost).
    ready: Notify,
    cancel: CancellationToken,
    hedges: AtomicU64,
    steals: AtomicU64,
    steal: bool,
    /// Average fetch rate in bytes/s (0 = no sample yet).
    avg_rate: AtomicU64,
    fetched: AtomicU64,
    /// Workers with an index below this value may fetch.
    active: AtomicUsize,
    peak_active: AtomicUsize,
    /// Bytes of completed blocks (fallback throughput signal).
    completed_bytes: AtomicU64,
    /// Moving average of block fetch time in microseconds (0 = no sample yet).
    avg_fetch_us: AtomicU64,
    /// Floor for the age at which an end-game duplicate may start.
    endgame_floor: Duration,
}

impl Shared {
    /// Age at which an in-flight block counts as straggling: twice the typical fetch time,
    /// but never below the floor.
    fn endgame_min_age(&self) -> Duration {
        let avg = Duration::from_micros(self.avg_fetch_us.load(Ordering::Relaxed));
        (avg * 2).max(self.endgame_floor)
    }

    fn note_rate(&self, bytes: u64, took: Duration) {
        let rate = (bytes as f64 / took.as_secs_f64().max(1e-4)) as u64;
        let old = self.avg_rate.load(Ordering::Relaxed);
        let new = if old == 0 {
            rate.max(1)
        } else {
            (old * 3 + rate) / 4
        };
        self.avg_rate.store(new, Ordering::Relaxed);
    }

    fn note_fetch(&self, took: Duration) {
        let us = took.as_micros().min(u64::MAX as u128) as u64;
        let old = self.avg_fetch_us.load(Ordering::Relaxed);
        let new = if old == 0 {
            us.max(1)
        } else {
            (old * 3 + us) / 4
        };
        self.avg_fetch_us.store(new, Ordering::Relaxed);
    }

    fn lock(&self) -> MutexGuard<'_, Window> {
        self.window.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct OrderedRangeReader {
    shared: Arc<Shared>,
    /// Dropping the set aborts every task.
    _tasks: JoinSet<()>,
}

impl OrderedRangeReader {
    /// Starts the workers. Must be called inside a tokio runtime.
    pub fn spawn(
        src: Arc<dyn RangeSource>,
        p: ReaderParams,
        gate: ConnectionGate,
        cancel: CancellationToken,
    ) -> Self {
        let window = Window::new(p.range, p.block_size, p.window_blocks);
        let n_blocks = window.n_blocks();
        let shared = Arc::new(Shared {
            window: Mutex::new(window),
            work: Notify::new(),
            ready: Notify::new(),
            cancel: cancel.child_token(),
            hedges: AtomicU64::new(0),
            steals: AtomicU64::new(0),
            steal: p.steal,
            avg_rate: AtomicU64::new(0),
            fetched: AtomicU64::new(0),
            active: AtomicUsize::new(0),
            peak_active: AtomicUsize::new(0),
            completed_bytes: AtomicU64::new(0),
            avg_fetch_us: AtomicU64::new(0),
            endgame_floor: p.hedge_after.min(Duration::from_millis(50)),
        });
        let mut tasks = JoinSet::new();
        if n_blocks > 0 {
            let n_workers = p.workers.clamp(1, n_blocks);
            let start = p
                .adaptive
                .map_or(n_workers, |a| a.start.clamp(1, n_workers));
            shared.active.store(start, Ordering::SeqCst);
            shared.peak_active.store(start, Ordering::SeqCst);
            for idx in 0..n_workers {
                tasks.spawn(worker(shared.clone(), src.clone(), gate.clone(), idx));
            }
            if let Some(a) = p.adaptive.filter(|_| n_workers > 1) {
                tasks.spawn(control(shared.clone(), src.clone(), a, n_workers));
            }
            tasks.spawn(hedger(shared.clone(), src, gate, p.hedge_after));
        }
        Self {
            shared,
            _tasks: tasks,
        }
    }

    /// Next block in strictly ascending order, `None` at the end. After an error it returns
    /// `None`.
    pub async fn next_block(&mut self) -> Result<Option<Bytes>> {
        loop {
            // Register for wake-ups before looking at the state (no lost wake-up).
            let ready = self.shared.ready.notified();
            tokio::pin!(ready);
            ready.as_mut().enable();
            let next = self.shared.lock().advance();
            match next {
                Next::Block(b) => {
                    self.shared.work.notify_waiters();
                    return Ok(Some(b));
                }
                Next::Done => return Ok(None),
                Next::Failed(e) => {
                    self.shared.cancel.cancel(); // stop whatever is still running
                    return Err(e);
                }
                Next::Pending => {}
            }
            if self.shared.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            tokio::select! {
                _ = &mut ready => {}
                _ = self.shared.cancel.cancelled() => {}
            }
        }
    }

    pub fn stats(&self) -> ReaderStats {
        self.stats_handle().get()
    }

    /// A cloneable view of the statistics that stays usable after the reader has been moved
    /// (for example into a blocking adapter).
    pub fn stats_handle(&self) -> StatsHandle {
        StatsHandle {
            shared: self.shared.clone(),
        }
    }
}

#[derive(Clone)]
pub struct StatsHandle {
    shared: Arc<Shared>,
}

impl StatsHandle {
    pub fn get(&self) -> ReaderStats {
        ReaderStats {
            peak_buffered_bytes: self.shared.lock().peak_claimed_bytes(),
            hedges: self.shared.hedges.load(Ordering::SeqCst),
            steals: self.shared.steals.load(Ordering::SeqCst),
            blocks_fetched: self.shared.fetched.load(Ordering::SeqCst),
            active_workers: self.shared.active.load(Ordering::SeqCst),
            peak_active_workers: self.shared.peak_active.load(Ordering::SeqCst),
        }
    }
}

impl Drop for OrderedRangeReader {
    fn drop(&mut self) {
        self.shared.cancel.cancel();
    }
}

/// Samples throughput and throttling signals and moves `active` accordingly.
async fn control(shared: Arc<Shared>, src: Arc<dyn RangeSource>, a: AdaptiveParams, max: usize) {
    let mut ctl = Controller::new(max, a.start);
    let total = |s: &Shared, src: &Arc<dyn RangeSource>| {
        src.bytes_received()
            .max(s.completed_bytes.load(Ordering::Relaxed))
    };
    let mut last_bytes = total(&shared, &src);
    let mut last_events = src.throttle_events();
    let mut last_at = Instant::now();
    loop {
        tokio::select! {
            _ = shared.cancel.cancelled() => return,
            _ = tokio::time::sleep(a.interval) => {}
        }
        {
            let w = shared.lock();
            if w.is_failed() || w.is_done() {
                return;
            }
        }
        if src.held() {
            // A pause is not a slow connection.
            last_bytes = total(&shared, &src);
            last_events = src.throttle_events();
            last_at = Instant::now();
            continue;
        }
        let now = Instant::now();
        let secs = now.duration_since(last_at).as_secs_f64().max(1e-3);
        let (bytes, events) = (total(&shared, &src), src.throttle_events());
        let sample = Sample {
            bytes_per_sec: bytes.saturating_sub(last_bytes) as f64 / secs,
            errors_429_503: events.saturating_sub(last_events).min(u32::MAX as u64) as u32,
            timeouts: 0,
        };
        (last_bytes, last_events, last_at) = (bytes, events, now);
        let target = ctl.on_sample(sample).target_workers.clamp(1, max);
        shared.active.store(target, Ordering::SeqCst);
        shared.peak_active.fetch_max(target, Ordering::SeqCst);
        shared.work.notify_waiters();
    }
}

enum Claim {
    /// The first fetch of a block, with the handle a steal may use to cut it short.
    Original(usize, ByteRange, Option<Arc<RangeCtl>>),
    /// A duplicate of a whole block.
    Hedge(usize, ByteRange),
    /// The tail of a block whose victim was cut short.
    Steal(usize, ByteRange),
}

async fn worker(shared: Arc<Shared>, src: Arc<dyn RangeSource>, gate: ConnectionGate, idx: usize) {
    loop {
        let notified = shared.work.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if idx >= shared.active.load(Ordering::SeqCst) {
            // Parked by the controller; woken when the target changes.
            if shared.lock().is_failed() {
                return;
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = shared.cancel.cancelled() => return,
            }
            continue;
        }
        let mut endgame = false;
        let claim = {
            let mut w = shared.lock();
            if w.is_failed() || shared.cancel.is_cancelled() {
                return;
            }
            let now = Instant::now();
            match w.claim_next(now) {
                Some(idx) => Some(Claim::Original(idx, w.block_range(idx), w.ctl_of(idx))),
                None if w.is_done() => return,
                // Nothing left to claim: help with the slowest in-flight block, first by
                // taking the tail of a slow one, else by duplicating a straggler.
                None if w.exhausted() => {
                    endgame = true;
                    let rate = shared.avg_rate.load(Ordering::Relaxed) as f64;
                    let cands = if shared.steal {
                        w.steal_candidates(now)
                    } else {
                        Vec::new()
                    };
                    let plan = pick_steal(&cands, rate);
                    match plan.and_then(|p| w.apply_steal(p).map(|tail| (p.block, tail))) {
                        Some((idx, tail)) => Some(Claim::Steal(idx, tail)),
                        None => pick_hedge(&cands, rate)
                            .filter(|idx| w.hedge_block(*idx))
                            .or_else(|| w.claim_endgame(now, shared.endgame_min_age()))
                            .map(|idx| Claim::Hedge(idx, w.block_range(idx))),
                    }
                }
                None => None,
            }
        };
        match claim {
            Some(Claim::Original(idx, range, ctl)) => {
                fetch_block(&shared, &src, &gate, idx, range, ctl).await;
            }
            Some(Claim::Hedge(idx, range)) => {
                shared.hedges.fetch_add(1, Ordering::SeqCst);
                fetch_block(&shared, &src, &gate, idx, range, None).await;
            }
            Some(Claim::Steal(idx, tail)) => {
                shared.steals.fetch_add(1, Ordering::SeqCst);
                fetch_tail(&shared, &src, &gate, idx, tail).await;
            }
            None => {
                // In the end-game, eligibility depends on time, so poll.
                let poll = async {
                    if endgame {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                tokio::select! {
                    _ = &mut notified => {}
                    _ = poll => {}
                    _ = shared.cancel.cancelled() => return,
                }
            }
        }
    }
}

/// One extra task that duplicates a stalled head block. It never claims new blocks.
async fn hedger(
    shared: Arc<Shared>,
    src: Arc<dyn RangeSource>,
    gate: ConnectionGate,
    after: Duration,
) {
    let tick = (after / 4).clamp(Duration::from_millis(10), Duration::from_millis(250));
    loop {
        tokio::select! {
            _ = shared.cancel.cancelled() => return,
            _ = tokio::time::sleep(tick) => {}
        }
        let claim = {
            let mut w = shared.lock();
            if w.is_failed() || w.is_done() {
                return;
            }
            w.claim_hedge(Instant::now(), after)
                .map(|idx| (idx, w.block_range(idx)))
        };
        if let Some((idx, range)) = claim {
            shared.hedges.fetch_add(1, Ordering::SeqCst);
            fetch_block(&shared, &src, &gate, idx, range, None).await;
        }
    }
}

/// Fetches one block and reports the result to the window. The gate permit is taken only
/// after the block was claimed, so a worker never holds a permit while waiting for space.
async fn fetch_block(
    shared: &Shared,
    src: &Arc<dyn RangeSource>,
    gate: &ConnectionGate,
    idx: usize,
    range: ByteRange,
    ctl: Option<Arc<RangeCtl>>,
) {
    let permit = tokio::select! {
        _ = shared.cancel.cancelled() => return,
        p = gate.acquire() => match p {
            Ok(p) => p,
            Err(_) => return,
        },
    };
    let started = Instant::now();
    let result = tokio::select! {
        _ = shared.cancel.cancelled() => return,
        r = async {
            match &ctl {
                Some(c) => src.read_range_ctl(range, c.clone()).await,
                None => src.read_range(range).await,
            }
        } => r,
    };
    drop(permit);
    // A cut-short fetch only has to reach its limit; the window trims it to the split point.
    let need = ctl
        .as_ref()
        .map_or(range.len(), |c| c.limit().min(range.len()));
    let result = result.and_then(|b| {
        let ok = if ctl.is_some() {
            b.len() as u64 >= need
        } else {
            b.len() as u64 == range.len()
        };
        if ok {
            Ok(b)
        } else {
            Err(Error::Network(format!(
                "short read: got {} of {} bytes",
                b.len(),
                range.len()
            )))
        }
    });
    match result {
        Ok(bytes) => {
            shared.fetched.fetch_add(1, Ordering::SeqCst);
            shared.note_fetch(started.elapsed());
            shared.note_rate(bytes.len() as u64, started.elapsed());
            shared
                .completed_bytes
                .fetch_add(range.len(), Ordering::Relaxed);
            let accepted = shared.lock().complete(idx, bytes);
            if accepted {
                shared.ready.notify_one();
            }
        }
        Err(e) => {
            let mut w = shared.lock();
            if w.release_copy(idx) {
                return; // another copy of this block is still running
            }
            // In-flight blocks below this one keep running so they can still be delivered.
            w.fail(idx, e);
            drop(w);
            shared.ready.notify_one();
            shared.work.notify_waiters();
        }
    }
}

/// Fetches the stolen tail of a split block and hands it to the window.
async fn fetch_tail(
    shared: &Shared,
    src: &Arc<dyn RangeSource>,
    gate: &ConnectionGate,
    idx: usize,
    range: ByteRange,
) {
    let permit = tokio::select! {
        _ = shared.cancel.cancelled() => return,
        p = gate.acquire() => match p {
            Ok(p) => p,
            Err(_) => return,
        },
    };
    let started = Instant::now();
    let result = tokio::select! {
        _ = shared.cancel.cancelled() => return,
        r = src.read_range(range) => r,
    };
    drop(permit);
    let result = result.and_then(|b| {
        if b.len() as u64 == range.len() {
            Ok(b)
        } else {
            Err(Error::Network(format!(
                "short read: got {} of {} bytes",
                b.len(),
                range.len()
            )))
        }
    });
    match result {
        Ok(bytes) => {
            shared.note_rate(bytes.len() as u64, started.elapsed());
            if shared.lock().complete_second(idx, bytes) {
                shared.ready.notify_one();
            }
        }
        Err(e) => {
            // The block cannot be finished by its victim alone; a hedge copy may still win.
            shared.lock().fail_part(idx, e);
            shared.ready.notify_one();
            shared.work.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::io::Read;
    use std::sync::atomic::AtomicUsize;
    use zs_core::SourceIdentity;
    use zs_testkit::fixtures::pseudo_random;
    use zs_testkit::MemSource;

    const KIB: u64 = 1024;

    fn mix(a: u64, b: u64, c: u64) -> u64 {
        let mut x =
            a.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ b.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) ^ c;
        x ^= x >> 33;
        x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        x ^ (x >> 29)
    }

    fn params(range: ByteRange, block: u64, window_blocks: usize, workers: usize) -> ReaderParams {
        ReaderParams {
            range,
            block_size: block,
            window_blocks,
            workers,
            hedge_after: Duration::from_secs(60),
            adaptive: None,
            steal: true,
        }
    }

    async fn collect(mut r: OrderedRangeReader) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(b) = r.next_block().await? {
            out.extend_from_slice(&b);
        }
        Ok(out)
    }

    /// Wraps `MemSource` with fault injection and concurrency tracking.
    struct Wrap {
        inner: MemSource,
        fail_start: Option<u64>,
        short_start: Option<u64>,
        delay: Duration,
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    impl Wrap {
        fn new(data: Vec<u8>) -> Self {
            Self {
                inner: MemSource::new(data),
                fail_start: None,
                short_start: None,
                delay: Duration::ZERO,
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl RangeSource for Wrap {
        fn identity(&self) -> &SourceIdentity {
            self.inner.identity()
        }
        async fn read_range(&self, range: ByteRange) -> Result<Bytes> {
            let a = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(a, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let r = if Some(range.start) == self.fail_start {
                Err(Error::Corrupt("injected".into()))
            } else if Some(range.start) == self.short_start {
                self.inner
                    .read_range(range)
                    .await
                    .map(|b| b.slice(..b.len() - 1))
            } else {
                self.inner.read_range(range).await
            };
            self.active.fetch_sub(1, Ordering::SeqCst);
            r
        }
        async fn read_suffix(&self, n: u64) -> Result<Bytes> {
            self.inner.read_suffix(n).await
        }
        async fn open_full_stream(&self) -> Result<zs_core::ByteStream> {
            self.inner.open_full_stream().await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn output_equals_source_for_50_random_delay_seeds() {
        let data = pseudo_random(1, 10 * 1024 * 1024);
        let total = data.len() as u64;
        for seed in 0..50u64 {
            let src = Arc::new(MemSource::new(data.clone()).with_delay_hook(Arc::new(
                move |r, prior| Duration::from_micros(mix(seed, r.start, prior as u64) % 3000),
            )));
            let r = OrderedRangeReader::spawn(
                src.clone(),
                params(ByteRange::new(0, total), 64 * KIB, 8, 8),
                ConnectionGate::new(8),
                CancellationToken::new(),
            );
            let stats_src = r.shared.clone();
            let got = collect(r).await.unwrap();
            assert!(got == data, "seed {seed}: output differs");
            let peak = stats_src.lock().peak_claimed_bytes();
            assert!(peak <= 8 * 64 * KIB, "seed {seed}: peak {peak}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn slow_consumer_applies_backpressure() {
        let data = pseudo_random(2, 2 * 1024 * 1024);
        let mut wrap = Wrap::new(data.clone());
        wrap.delay = Duration::from_millis(1);
        let src = Arc::new(wrap);
        let mut r = OrderedRangeReader::spawn(
            src.clone(),
            params(ByteRange::new(0, data.len() as u64), 64 * KIB, 4, 8),
            ConnectionGate::new(8),
            CancellationToken::new(),
        );
        let mut out = Vec::new();
        while let Some(b) = r.next_block().await.unwrap() {
            out.extend_from_slice(&b);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(out == data);
        assert!(
            src.max_active.load(Ordering::SeqCst) <= 4,
            "more fetches than window blocks"
        );
        assert!(r.stats().peak_buffered_bytes <= 4 * 64 * KIB);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn error_on_block_5_surfaces_after_blocks_0_to_4() {
        let data = pseudo_random(3, 20 * 64 * 1024);
        let mut wrap = Wrap::new(data.clone());
        wrap.fail_start = Some(5 * 64 * KIB);
        wrap.delay = Duration::from_millis(2);
        let src = Arc::new(wrap);
        let mut r = OrderedRangeReader::spawn(
            src.clone(),
            params(ByteRange::new(0, data.len() as u64), 64 * KIB, 8, 4),
            ConnectionGate::new(4),
            CancellationToken::new(),
        );
        for i in 0..5usize {
            let b = r.next_block().await.unwrap().unwrap();
            assert_eq!(&b[..], &data[i * 65536..(i + 1) * 65536], "block {i}");
        }
        assert!(matches!(r.next_block().await, Err(Error::Corrupt(_))));
        assert!(
            matches!(r.next_block().await, Ok(None)),
            "fused after the error"
        );
        drop(r);
        wait_for_strong_count(&src, 1).await;
    }

    async fn wait_for_strong_count<T>(a: &Arc<T>, want: usize) {
        for _ in 0..200 {
            if Arc::strong_count(a) == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("strong count is {}, wanted {want}", Arc::strong_count(a));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dropping_the_reader_stops_all_tasks() {
        let data = pseudo_random(4, 4 * 1024 * 1024);
        let mut wrap = Wrap::new(data.clone());
        wrap.delay = Duration::from_millis(5);
        let src = Arc::new(wrap);
        let mut r = OrderedRangeReader::spawn(
            src.clone(),
            params(ByteRange::new(0, data.len() as u64), 64 * KIB, 8, 8),
            ConnectionGate::new(8),
            CancellationToken::new(),
        );
        r.next_block().await.unwrap().unwrap();
        assert!(Arc::strong_count(&src) > 1);
        drop(r);
        wait_for_strong_count(&src, 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stalled_head_block_is_hedged() {
        let data = pseudo_random(5, 16 * 64 * 1024);
        let src = Arc::new(
            MemSource::new(data.clone()).with_delay_hook(Arc::new(|r, prior| {
                if r.start == 0 && prior == 0 {
                    Duration::from_secs(2)
                } else {
                    Duration::ZERO
                }
            })),
        );
        let mut p = params(ByteRange::new(0, data.len() as u64), 64 * KIB, 8, 4);
        p.hedge_after = Duration::from_millis(100);
        let t = Instant::now();
        let r = OrderedRangeReader::spawn(src, p, ConnectionGate::new(8), CancellationToken::new());
        let shared = r.shared.clone();
        let got = collect(r).await.unwrap();
        assert!(got == data);
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "took {:?}",
            t.elapsed()
        );
        assert!(shared.hedges.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn endgame_duplicates_a_stalled_middle_block_and_never_more_than_twice() {
        let data = pseudo_random(21, 16 * 64 * 1024);
        let max_copies = Arc::new(AtomicUsize::new(0));
        let seen = max_copies.clone();
        let src = Arc::new(MemSource::new(data.clone()).with_delay_hook(Arc::new(
            move |r, prior| {
                seen.fetch_max(prior as usize + 1, Ordering::SeqCst);
                if r.start == 5 * 64 * KIB && prior == 0 {
                    Duration::from_secs(2)
                } else {
                    Duration::ZERO
                }
            },
        )));
        // hedge_after is far away: only the end-game rule can save this download.
        let mut p = params(ByteRange::new(0, data.len() as u64), 64 * KIB, 16, 8);
        p.hedge_after = Duration::from_secs(60);
        let t = Instant::now();
        let r = OrderedRangeReader::spawn(src, p, ConnectionGate::new(8), CancellationToken::new());
        let stats = r.stats_handle();
        let got = collect(r).await.unwrap();
        assert!(got == data);
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "took {:?}",
            t.elapsed()
        );
        assert!(stats.get().hedges >= 1);
        assert!(max_copies.load(Ordering::SeqCst) <= 2);
    }

    #[tokio::test]
    async fn empty_range_ends_at_once() {
        let src = Arc::new(MemSource::new(vec![1; 100]));
        let mut r = OrderedRangeReader::spawn(
            src.clone(),
            params(ByteRange::new(10, 10), 64 * KIB, 4, 4),
            ConnectionGate::new(4),
            CancellationToken::new(),
        );
        assert!(r.next_block().await.unwrap().is_none());
        assert_eq!(src.calls(), 0);
    }

    #[tokio::test]
    async fn range_shorter_than_a_block_and_nonzero_start() {
        let data = pseudo_random(6, 10_000);
        let src = Arc::new(MemSource::new(data.clone()));
        let r = OrderedRangeReader::spawn(
            src.clone(),
            params(ByteRange::new(100, 300), 64 * KIB, 4, 4),
            ConnectionGate::new(4),
            CancellationToken::new(),
        );
        assert_eq!(collect(r).await.unwrap(), data[100..300]);
        let r = OrderedRangeReader::spawn(
            src,
            params(ByteRange::new(1_000, 9_001), 700, 3, 5),
            ConnectionGate::new(5),
            CancellationToken::new(),
        );
        assert_eq!(collect(r).await.unwrap(), data[1_000..9_001]);
    }

    #[tokio::test]
    async fn short_read_is_an_error_not_silent_truncation() {
        let data = pseudo_random(7, 4 * 64 * 1024);
        let mut wrap = Wrap::new(data.clone());
        wrap.short_start = Some(64 * KIB);
        let r = OrderedRangeReader::spawn(
            Arc::new(wrap),
            params(ByteRange::new(0, data.len() as u64), 64 * KIB, 4, 2),
            ConnectionGate::new(2),
            CancellationToken::new(),
        );
        assert!(matches!(collect(r).await, Err(Error::Network(_))));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn gate_of_one_still_completes() {
        let data = pseudo_random(8, 1024 * 1024);
        let src = Arc::new(Wrap::new(data.clone()));
        let r = OrderedRangeReader::spawn(
            src.clone(),
            params(ByteRange::new(0, data.len() as u64), 64 * KIB, 8, 4),
            ConnectionGate::new(1),
            CancellationToken::new(),
        );
        assert!(collect(r).await.unwrap() == data);
        assert_eq!(src.max_active.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn window_smaller_than_worker_count_completes() {
        let data = pseudo_random(9, 2 * 1024 * 1024);
        let src = Arc::new(
            MemSource::new(data.clone()).with_delay_hook(Arc::new(|r, p| {
                Duration::from_micros(mix(9, r.start, p as u64) % 1500)
            })),
        );
        let r = OrderedRangeReader::spawn(
            src,
            params(ByteRange::new(0, data.len() as u64), 64 * KIB, 2, 8),
            ConnectionGate::new(8),
            CancellationToken::new(),
        );
        assert!(collect(r).await.unwrap() == data);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn external_cancel_returns_cancelled() {
        let mut wrap = Wrap::new(vec![0; 1024 * 1024]);
        wrap.delay = Duration::from_secs(5);
        let token = CancellationToken::new();
        let mut r = OrderedRangeReader::spawn(
            Arc::new(wrap),
            params(ByteRange::new(0, 1024 * 1024), 64 * KIB, 4, 4),
            ConnectionGate::new(4),
            token.clone(),
        );
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            token.cancel();
        });
        assert!(matches!(r.next_block().await, Err(Error::Cancelled)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stream_and_blocking_read_adapters_match_source() {
        let data = pseudo_random(10, 700_000);
        let src = Arc::new(MemSource::new(data.clone()));
        let range = ByteRange::new(0, data.len() as u64);
        let r = OrderedRangeReader::spawn(
            src.clone(),
            params(range, 64 * KIB, 4, 4),
            ConnectionGate::new(4),
            CancellationToken::new(),
        );
        let mut s = Box::pin(r.into_stream());
        let mut via_stream = Vec::new();
        while let Some(b) = s.next().await {
            via_stream.extend_from_slice(&b.unwrap());
        }
        assert!(via_stream == data);

        let r = OrderedRangeReader::spawn(
            src,
            params(range, 64 * KIB, 4, 4),
            ConnectionGate::new(4),
            CancellationToken::new(),
        );
        let handle = tokio::runtime::Handle::current();
        let via_read = tokio::task::spawn_blocking(move || {
            let mut rd = r.into_blocking_read(handle);
            let mut out = Vec::new();
            rd.read_to_end(&mut out).map(|_| out)
        })
        .await
        .unwrap()
        .unwrap();
        assert!(via_read == data);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn blocking_read_wraps_errors_with_the_original() {
        let mut wrap = Wrap::new(vec![3; 256 * 1024]);
        wrap.fail_start = Some(0);
        let r = OrderedRangeReader::spawn(
            Arc::new(wrap),
            params(ByteRange::new(0, 256 * 1024), 64 * KIB, 4, 2),
            ConnectionGate::new(2),
            CancellationToken::new(),
        );
        let handle = tokio::runtime::Handle::current();
        let err = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 16];
            r.into_blocking_read(handle).read(&mut buf).unwrap_err()
        })
        .await
        .unwrap();
        let inner = err.get_ref().and_then(|e| e.downcast_ref::<Error>());
        assert!(matches!(inner, Some(Error::Corrupt(_))), "{err:?}");
    }
}
