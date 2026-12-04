//! A generic ordered parallel map: jobs run on several threads, results come back in input
//! order, and at most `max_in_flight` results exist (running or waiting for the consumer) at
//! any moment, which bounds memory.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use zs_core::{Error, Result};

struct Permits {
    free: Mutex<usize>,
    cv: Condvar,
}

impl Permits {
    /// Takes a permit, or returns `false` when `stop` is set first.
    fn acquire(&self, stop: &AtomicBool) -> bool {
        let mut n = self.free.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            if *n > 0 {
                *n -= 1;
                return true;
            }
            n = self.cv.wait(n).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn release(&self) {
        *self.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.cv.notify_one();
    }
}

enum Msg<O> {
    Out(u64, Result<O>),
    /// The dispatcher read this many inputs in total.
    Total(u64),
}

pub struct OrderedMap<O> {
    rx: Receiver<Msg<O>>,
    pending: BTreeMap<u64, Result<O>>,
    next_seq: u64,
    total: Option<u64>,
    permits: Arc<Permits>,
    stop: Arc<AtomicBool>,
    failed: bool,
}

impl<O: Send + 'static> OrderedMap<O> {
    /// Starts one dispatcher thread (which pulls `inputs` and hands them out) and `threads`
    /// workers running `f`. An `Err` input becomes an `Err` output at its position without
    /// calling `f`.
    pub fn new<I, F>(
        inputs: impl Iterator<Item = Result<I>> + Send + 'static,
        f: F,
        threads: usize,
        max_in_flight: usize,
    ) -> Self
    where
        I: Send + 'static,
        F: Fn(I) -> Result<O> + Send + Sync + 'static,
    {
        let threads = threads.max(1);
        let permits = Arc::new(Permits {
            free: Mutex::new(max_in_flight.max(1)),
            cv: Condvar::new(),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (out_tx, rx) = mpsc::channel::<Msg<O>>();
        let (job_tx, job_rx) = mpsc::channel::<(u64, I)>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let f = Arc::new(f);

        for _ in 0..threads {
            let (job_rx, out_tx, f) = (job_rx.clone(), out_tx.clone(), f.clone());
            thread::spawn(move || loop {
                let job = job_rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                let Ok((seq, input)) = job else { return };
                if out_tx.send(Msg::Out(seq, f(input))).is_err() {
                    return;
                }
            });
        }
        let (d_permits, d_stop) = (permits.clone(), stop.clone());
        thread::spawn(move || {
            let mut seq = 0u64;
            for input in inputs {
                if !d_permits.acquire(&d_stop) {
                    return;
                }
                match input {
                    Ok(i) => {
                        if job_tx.send((seq, i)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        if out_tx.send(Msg::Out(seq, Err(e))).is_err() {
                            return;
                        }
                    }
                }
                seq += 1;
            }
            let _ = out_tx.send(Msg::Total(seq));
        });
        Self {
            rx,
            pending: BTreeMap::new(),
            next_seq: 0,
            total: None,
            permits,
            stop,
            failed: false,
        }
    }

    /// The next result in input order, `None` after the last. After an error it returns
    /// `None`.
    #[allow(clippy::should_implement_trait)] // fallible, unlike `Iterator::next`
    pub fn next(&mut self) -> Result<Option<O>> {
        if self.failed {
            return Ok(None);
        }
        loop {
            if let Some(r) = self.pending.remove(&self.next_seq) {
                self.next_seq += 1;
                self.permits.release();
                return match r {
                    Ok(o) => Ok(Some(o)),
                    Err(e) => {
                        self.failed = true;
                        self.stop.store(true, Ordering::SeqCst);
                        self.permits.cv.notify_all();
                        Err(e)
                    }
                };
            }
            if self.total == Some(self.next_seq) {
                return Ok(None);
            }
            match self.rx.recv() {
                Ok(Msg::Out(seq, r)) => {
                    self.pending.insert(seq, r);
                }
                Ok(Msg::Total(n)) => self.total = Some(n),
                Err(_) => {
                    self.failed = true;
                    return Err(Error::Io(std::io::Error::other(
                        "parallel decoder stopped unexpectedly",
                    )));
                }
            }
        }
    }
}

impl<O> Drop for OrderedMap<O> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.permits.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::{Duration, Instant};

    fn inputs(n: u64) -> impl Iterator<Item = Result<u64>> + Send + 'static {
        (0..n).map(Ok)
    }

    fn collect<O: Send + 'static>(mut m: OrderedMap<O>) -> Result<Vec<O>> {
        let mut v = Vec::new();
        while let Some(o) = m.next()? {
            v.push(o);
        }
        Ok(v)
    }

    #[test]
    fn order_is_preserved_under_random_durations() {
        let m = OrderedMap::new(
            inputs(60),
            |i| {
                // Pseudo-random 0..6 ms, unrelated to the order.
                thread::sleep(Duration::from_micros((i * 2654435761 % 6) * 1000));
                Ok(i * 10)
            },
            4,
            8,
        );
        assert_eq!(
            collect(m).unwrap(),
            (0..60).map(|i| i * 10).collect::<Vec<_>>()
        );
    }

    #[test]
    fn empty_input_ends_immediately() {
        let m = OrderedMap::new(inputs(0), Ok, 2, 2);
        assert!(collect(m).unwrap().is_empty());
    }

    #[test]
    fn outputs_in_flight_never_exceed_the_limit() {
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (l, p) = (live.clone(), peak.clone());
        let mut m = OrderedMap::new(
            inputs(40),
            move |i| {
                let now = l.fetch_add(1, SeqCst) + 1;
                p.fetch_max(now, SeqCst);
                Ok(i)
            },
            4,
            3,
        );
        // A slow consumer lets the workers run ahead as far as the permits allow.
        while let Some(_o) = m.next().unwrap() {
            thread::sleep(Duration::from_millis(2));
            live.fetch_sub(1, SeqCst);
        }
        // Permits come back when the consumer *takes* an output, so the one it is holding
        // does not count against the limit: at most `max_in_flight + 1` exist at once.
        let peak = peak.load(SeqCst);
        assert!((2..=4).contains(&peak), "peak {peak}");
    }

    #[test]
    fn an_error_in_job_3_surfaces_after_jobs_0_to_2() {
        let mut m = OrderedMap::new(
            inputs(10),
            |i| {
                if i == 3 {
                    Err(Error::Corrupt("job 3".into()))
                } else {
                    Ok(i)
                }
            },
            3,
            5,
        );
        for want in 0..3 {
            assert_eq!(m.next().unwrap(), Some(want));
        }
        assert!(matches!(m.next(), Err(Error::Corrupt(_))));
        assert_eq!(m.next().unwrap(), None, "fused after the error");
    }

    #[test]
    fn an_error_input_is_delivered_in_position_without_calling_f() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let src = vec![
            Ok(0u64),
            Ok(1),
            Err(Error::Network("read failed".into())),
            Ok(3),
        ];
        let mut m = OrderedMap::new(
            src.into_iter(),
            move |i| {
                c.fetch_add(1, SeqCst);
                Ok(i)
            },
            2,
            4,
        );
        assert_eq!(m.next().unwrap(), Some(0));
        assert_eq!(m.next().unwrap(), Some(1));
        assert!(matches!(m.next(), Err(Error::Network(_))));
        assert!(calls.load(SeqCst) <= 3);
    }

    #[test]
    fn dropping_stops_all_threads() {
        struct Guard(Arc<AtomicUsize>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, SeqCst);
            }
        }
        let alive = Arc::new(AtomicUsize::new(0));
        let a = alive.clone();
        let inputs = std::iter::from_fn(|| Some(Ok(0u64)));
        let m = OrderedMap::new(
            inputs,
            move |i| {
                a.fetch_add(1, SeqCst);
                let _g = Guard(a.clone());
                thread::sleep(Duration::from_millis(1));
                Ok(i)
            },
            3,
            2,
        );
        thread::sleep(Duration::from_millis(30));
        drop(m);
        // The dispatcher is blocked on a permit; dropping must wake it and end the endless
        // input. Jobs still running finish; none are started afterwards.
        let t = Instant::now();
        thread::sleep(Duration::from_millis(100));
        let settled = alive.load(SeqCst);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(alive.load(SeqCst), settled, "no new work after drop");
        assert!(t.elapsed() < Duration::from_secs(5));
        assert_eq!(settled, 0, "no job is still running");
    }
}
