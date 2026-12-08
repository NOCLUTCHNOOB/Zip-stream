//! Progress display: an indicatif bar on a terminal, plain lines otherwise.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressStyle};
use zs_engine::{ProgressEvent, ProgressSink};

pub struct CliProgress {
    bar: Option<ProgressBar>,
    fetched: AtomicU64,
    total_compressed: AtomicU64,
    entries_done: AtomicU64,
    total_entries: AtomicU64,
    last_line: Mutex<Instant>,
}

impl CliProgress {
    pub fn new(tty: bool) -> Arc<Self> {
        let bar = tty.then(|| {
            let b = ProgressBar::new(0);
            b.set_style(
                ProgressStyle::with_template(
                    "{bar:40.cyan/blue} {bytes}/{total_bytes} {bytes_per_sec} eta {eta} | {msg}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
            b
        });
        Arc::new(Self {
            bar,
            fetched: AtomicU64::new(0),
            total_compressed: AtomicU64::new(0),
            entries_done: AtomicU64::new(0),
            total_entries: AtomicU64::new(0),
            last_line: Mutex::new(Instant::now()),
        })
    }

    fn message(&self) -> String {
        format!(
            "{}/{} entries",
            self.entries_done.load(Ordering::Relaxed),
            self.total_entries.load(Ordering::Relaxed)
        )
    }

    fn plain_line(&self, force: bool) {
        let Ok(mut last) = self.last_line.lock() else {
            return;
        };
        if force || last.elapsed() >= Duration::from_secs(1) {
            *last = Instant::now();
            eprintln!(
                "fetched {} / {} MiB, {}",
                self.fetched.load(Ordering::Relaxed) >> 20,
                self.total_compressed.load(Ordering::Relaxed) >> 20,
                self.message()
            );
        }
    }

    /// Call once when extraction ends (successfully or not).
    pub fn finish(&self) {
        match &self.bar {
            Some(b) => b.finish_and_clear(),
            None => self.plain_line(true),
        }
    }
}

impl ProgressSink for CliProgress {
    fn on_event(&self, ev: ProgressEvent) {
        match ev {
            ProgressEvent::Planned {
                entries,
                compressed,
                ..
            } => {
                self.total_entries.store(entries, Ordering::Relaxed);
                self.total_compressed.store(compressed, Ordering::Relaxed);
                if let Some(b) = &self.bar {
                    b.set_length(compressed);
                    b.set_message(self.message());
                }
            }
            ProgressEvent::BytesFetched(n) => {
                self.fetched.fetch_add(n, Ordering::Relaxed);
                match &self.bar {
                    Some(b) => b.inc(n),
                    None => self.plain_line(false),
                }
            }
            ProgressEvent::Resumed {
                entries,
                compressed,
            } => {
                self.entries_done.fetch_add(entries, Ordering::Relaxed);
                self.fetched.fetch_add(compressed, Ordering::Relaxed);
                if let Some(b) = &self.bar {
                    b.inc(compressed);
                    b.reset_eta();
                    b.set_message(self.message());
                }
            }
            ProgressEvent::EntryStarted { .. } => {}
            ProgressEvent::EntryDone { .. } => {
                self.entries_done.fetch_add(1, Ordering::Relaxed);
                if let Some(b) = &self.bar {
                    b.set_message(self.message());
                }
            }
            ProgressEvent::Warning(w) => match &self.bar {
                Some(b) => b.println(format!("warning: {w}")),
                None => eprintln!("warning: {w}"),
            },
        }
    }
}
