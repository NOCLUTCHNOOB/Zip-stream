//! The app's logic. The window calls [`look`] for what was pasted or dropped, shows the
//! [`Found`] value, then calls [`run`] and polls [`Progress::snapshot`].

mod explain;
mod look;
mod progress;
mod queue;
mod run;
mod unfinished;

pub use explain::{explain, Failure};
pub use look::{look, place_in, Action, Found, Kind};
pub use progress::{Progress, Snapshot};
pub use queue::{QueueItem, SavedQueue};
pub use run::{run, run_tracked, Done, Job};
pub use unfinished::{Saved, Unfinished};
pub use zs_engine::{init, CancellationToken};

/// What was typed, pasted or dropped, without the spaces and quotes that come with copying
/// (Windows "Copy as path" adds quotes).
pub fn tidy_input(raw: &str) -> &str {
    let s = raw.trim();
    s.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .unwrap_or(s)
}

#[cfg(test)]
mod tests {
    #[test]
    fn input_is_tidied() {
        assert_eq!(super::tidy_input("  \"C:\\a b.zip\" \n"), "C:\\a b.zip");
        assert_eq!(super::tidy_input("http://x/y"), "http://x/y");
        assert_eq!(super::tidy_input("\""), "\"");
    }
}
