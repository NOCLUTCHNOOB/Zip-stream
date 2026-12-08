//! Progress as numbers the window can draw.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use zs_engine::{parse_input, Error, Input, LinkControl, LinkState, ProgressEvent, ProgressSink};

use crate::explain::{explain, Failure};
use crate::tidy_input;
use crate::unfinished::{Saved, Unfinished};

const RECENT: usize = 6;
const WARNINGS_KEPT: usize = 20;
const SPEED_WINDOW: Duration = Duration::from_secs(3);
const MAX_NAME: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    /// Bytes of the source handled, and its total (0 when unknown).
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub files_done: u64,
    /// 0 when unknown (tar and streamed archives).
    pub files_total: u64,
    pub bytes_per_second: u64,
    /// The file being written now.
    pub current: String,
    /// Latest finished files, newest first.
    pub recent: Vec<String>,
    /// For a folder run: "2 of 5: photos.zip".
    pub archive: String,
    /// "running", "paused", "expired" (a new link is needed) or "offline".
    pub state: &'static str,
    /// Whether Pause and a new link are possible for this run.
    pub can_pause: bool,
}

#[derive(Default)]
struct State {
    snap: Snapshot,
    recent: VecDeque<String>,
    warnings: Vec<String>,
    /// (when, bytes handled since the start of the run)
    samples: VecDeque<(Instant, u64)>,
    all_bytes: u64,
}

#[derive(Default)]
pub struct Progress {
    state: Mutex<State>,
    link: Mutex<Option<Arc<LinkControl>>>,
    /// Where this run is remembered, so a new link is remembered too.
    saved: Mutex<Option<(Saved, Unfinished)>>,
}

/// Names come from archives: keep them short enough to draw.
fn short(name: &str) -> String {
    if name.chars().count() <= MAX_NAME {
        return name.to_string();
    }
    let tail: String = name
        .chars()
        .rev()
        .take(MAX_NAME)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("\u{2026}{tail}")
}

impl Progress {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn attach(&self, link: Option<Arc<LinkControl>>) {
        if let Some(link) = &link {
            // A window can say so and offer a way out; it need not give up.
            link.hold_on_failure();
        }
        *self.link.lock().unwrap_or_else(PoisonError::into_inner) = link;
    }

    pub(crate) fn remember(&self, saved: Saved, item: Unfinished) {
        *self.saved.lock().unwrap_or_else(PoisonError::into_inner) = Some((saved, item));
    }

    fn link(&self) -> Option<Arc<LinkControl>> {
        self.link
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn pause(&self) {
        if let Some(link) = self.link() {
            link.pause();
        }
    }

    /// Also "try now" while offline.
    pub fn resume(&self) {
        if let Some(link) = self.link() {
            link.resume();
        }
    }

    /// Writes down what is known about the file being read.
    pub(crate) fn checkpoint(&self) {
        let Some(link) = self.link() else {
            return;
        };
        let fingerprint = Some(link.fingerprint());
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((list, item)) = saved.as_mut() {
            if item.fingerprint != fingerprint {
                item.fingerprint = fingerprint;
                list.put(item.clone());
            }
        }
    }

    /// Carries on with another link to the same file.
    pub async fn new_link(&self, text: &str) -> Result<(), Failure> {
        let Some(link) = self.link() else {
            return Err(Failure::plain("This run can't take a new link."));
        };
        let text = tidy_input(text);
        let Input::Link(url) = parse_input(text).map_err(|e| explain(&e))? else {
            return Err(Failure::plain("That isn't a link."));
        };
        link.replace(url).await.map_err(|e| match e {
            Error::RemoteChanged => {
                Failure::plain("That link is for a different file. Get the link for the same one.")
            }
            Error::RangeUnsupported => {
                Failure::plain("That link can't continue a download part-way.")
            }
            e => explain(&e),
        })?;
        let mut saved = self.saved.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((list, item)) = saved.as_mut() {
            item.input = text.to_string();
            list.put(item.clone());
        }
        Ok(())
    }

    /// Bytes actually fetched by this run (not counting what an earlier one left).
    pub(crate) fn fetched(&self) -> u64 {
        self.lock().all_bytes
    }

    /// A folder run is starting its next archive.
    pub(crate) fn next_archive(&self, label: String) {
        let mut s = self.lock();
        s.snap = Snapshot {
            archive: short(&label),
            ..Snapshot::default()
        };
    }

    pub(crate) fn warn(&self, text: &str) {
        let mut s = self.lock();
        if s.warnings.len() < WARNINGS_KEPT {
            s.warnings.push(short(text));
        }
    }

    pub(crate) fn take_warnings(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().warnings)
    }

    pub fn snapshot(&self) -> Snapshot {
        // For a link, count bytes as they arrive: whole pieces come in bursts.
        let link = self.link();
        let mut s = self.lock();
        let now = Instant::now();
        let all = link.as_ref().map_or(s.all_bytes, |l| l.received());
        s.samples.push_back((now, all));
        while s.samples.len() > 2
            && s.samples
                .front()
                .is_some_and(|(t, _)| now.duration_since(*t) > SPEED_WINDOW)
        {
            s.samples.pop_front();
        }
        let speed = s.samples.front().map_or(0, |(t, b)| {
            let secs = now.duration_since(*t).as_secs_f64();
            if secs < 0.2 {
                0
            } else {
                (all.saturating_sub(*b) as f64 / secs) as u64
            }
        });
        let state = match link.as_ref().map(|l| l.state()) {
            None | Some(LinkState::Running) => "running",
            Some(LinkState::Paused) => "paused",
            Some(LinkState::Expired) => "expired",
            Some(LinkState::Offline) => "offline",
        };
        Snapshot {
            state,
            can_pause: link.is_some(),
            bytes_per_second: if state == "running" { speed } else { 0 },
            recent: s.recent.iter().cloned().collect(),
            ..s.snap.clone()
        }
    }
}

impl ProgressSink for Progress {
    fn on_event(&self, ev: ProgressEvent) {
        match ev {
            ProgressEvent::Planned {
                entries,
                compressed,
                ..
            } => {
                let mut s = self.lock();
                s.snap.files_total = entries;
                s.snap.total_bytes = compressed;
            }
            ProgressEvent::BytesFetched(n) => {
                let mut s = self.lock();
                s.all_bytes += n;
                s.snap.done_bytes += n;
                if s.snap.total_bytes > 0 {
                    s.snap.done_bytes = s.snap.done_bytes.min(s.snap.total_bytes);
                }
            }
            ProgressEvent::Resumed {
                entries,
                compressed,
            } => {
                // Counts towards the bar, not towards the speed.
                let mut s = self.lock();
                s.snap.files_done += entries;
                s.snap.done_bytes += compressed;
            }
            ProgressEvent::EntryStarted { path } => self.lock().snap.current = short(&path),
            ProgressEvent::EntryDone { path, .. } => {
                let mut s = self.lock();
                s.snap.files_done += 1;
                s.recent.push_front(short(&path));
                s.recent.truncate(RECENT);
            }
            ProgressEvent::Warning(w) => self.warn(&w),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_keeps_the_latest() {
        let p = Progress::default();
        p.on_event(ProgressEvent::Planned {
            entries: 10,
            compressed: 100,
            uncompressed: 200,
        });
        p.on_event(ProgressEvent::BytesFetched(70));
        p.on_event(ProgressEvent::BytesFetched(70));
        for i in 0..9 {
            p.on_event(ProgressEvent::EntryDone {
                path: format!("f{i}"),
                bytes: 1,
            });
        }
        let s = p.snapshot();
        assert_eq!((s.done_bytes, s.total_bytes), (100, 100));
        assert_eq!((s.files_done, s.files_total), (9, 10));
        assert_eq!(s.recent.len(), RECENT);
        assert_eq!(s.recent[0], "f8");
        assert_eq!(short(&"é".repeat(500)).chars().count(), MAX_NAME + 1);
    }
}
