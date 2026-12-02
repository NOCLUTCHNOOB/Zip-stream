//! Progress reporting events.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgressEvent {
    Planned {
        entries: u64,
        compressed: u64,
        uncompressed: u64,
    },
    BytesFetched(u64),
    EntryStarted {
        path: String,
    },
    EntryDone {
        path: String,
        bytes: u64,
    },
    Warning(String),
}

pub trait ProgressSink: Send + Sync {
    fn on_event(&self, ev: ProgressEvent);
}

/// A sink that ignores everything.
pub struct NoProgress;

impl ProgressSink for NoProgress {
    fn on_event(&self, _ev: ProgressEvent) {}
}
