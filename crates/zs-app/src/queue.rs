//! The queue of runs waiting to start, kept in one small file so it survives closing the app.
//!
//! The window owns the queue; this only stores what it hands over and gives it back at the next
//! start. A password is never stored: it is removed on the way in and has no place in the file.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::run::Job;
use crate::unfinished::write_private;

/// Most items kept. A queue longer than this is a mistake, not a plan.
const MOST: usize = 200;

/// States worth keeping: what has not run, did not finish, or was stopped. What is done is not.
const KEPT_STATES: [&str; 3] = ["waiting", "failed", "stopped"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueItem {
    /// The job as the window sends it (see [`Job`]); checked when it is read back.
    pub job: Value,
    /// What the list shows.
    pub label: String,
    /// "waiting", "failed" or "stopped".
    pub state: String,
    #[serde(default)]
    pub message: String,
    /// The zip needs a password, which is not stored: the window asks for it again.
    #[serde(default)]
    pub needs_password: bool,
}

impl QueueItem {
    /// Whether this is safe and sensible to keep. Takes any password out of the job.
    fn clean(mut self) -> Option<Self> {
        if !KEPT_STATES.contains(&self.state.as_str()) {
            return None;
        }
        let object = self.job.as_object_mut()?;
        object.remove("password");
        // It must still be a job the app can run.
        serde_json::from_value::<Job>(self.job.clone()).ok()?;
        Some(self)
    }
}

#[derive(Clone, Debug)]
pub struct SavedQueue {
    file: PathBuf,
}

impl SavedQueue {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    /// What was saved; an unreadable or damaged file, and any item that is not a runnable job,
    /// is simply left out.
    pub fn load(&self) -> Vec<QueueItem> {
        let items: Vec<Value> = std::fs::read(&self.file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        items
            .into_iter()
            .filter_map(|v| serde_json::from_value::<QueueItem>(v).ok())
            .filter_map(QueueItem::clean)
            .take(MOST)
            .collect()
    }

    pub fn save(&self, items: Vec<QueueItem>) {
        let kept: Vec<QueueItem> = items
            .into_iter()
            .filter_map(QueueItem::clean)
            .take(MOST)
            .collect();
        if let Ok(json) = serde_json::to_vec_pretty(&kept) {
            write_private(&self.file, &json);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(state: &str, password: Option<&str>) -> QueueItem {
        let mut job = json!({
            "input": "http://h/a.zip", "action": "extract", "dest": "/d/a", "replace": false,
            "extra_space": 1073741824u64,
        });
        if let Some(p) = password {
            job["password"] = p.into();
        }
        QueueItem {
            job,
            label: "a.zip".into(),
            state: state.into(),
            message: String::new(),
            needs_password: password.is_some(),
        }
    }

    fn store() -> (tempfile::TempDir, SavedQueue) {
        let dir = tempfile::tempdir().unwrap();
        let queue = SavedQueue::new(dir.path().join("sub").join("queue.json"));
        (dir, queue)
    }

    #[test]
    fn the_queue_comes_back_in_order_with_its_options() {
        let (_dir, q) = store();
        assert!(q.load().is_empty(), "no file means an empty queue");
        let mut b = item("stopped", None);
        b.label = "b.zip".into();
        b.message = "Stopped".into();
        q.save(vec![item("waiting", None), b.clone()]);
        let back = q.load();
        assert_eq!(back.len(), 2);
        assert_eq!(back[1], b);
        assert_eq!(back[0].job["extra_space"], 1073741824u64);
    }

    #[test]
    fn a_password_never_reaches_the_file() {
        let (dir, q) = store();
        q.save(vec![item("waiting", Some("hunter2-the-password"))]);
        let on_disk = std::fs::read_to_string(dir.path().join("sub").join("queue.json")).unwrap();
        assert!(!on_disk.contains("hunter2"), "{on_disk}");
        assert!(!on_disk.contains("\"password\""), "{on_disk}");
        let back = q.load();
        assert!(back[0].needs_password, "the window still knows to ask");
        assert!(back[0].job.get("password").is_none());
    }

    #[test]
    fn finished_items_and_unknown_states_are_not_kept() {
        let (_dir, q) = store();
        q.save(vec![
            item("done", None),
            item("running", None),
            item("waiting", None),
        ]);
        assert_eq!(q.load().len(), 1);
    }

    #[test]
    fn something_that_is_not_a_job_is_dropped() {
        let (_dir, q) = store();
        let bad = QueueItem {
            job: json!({ "input": "x" }),
            ..item("waiting", None)
        };
        let not_an_object = QueueItem {
            job: json!("a string"),
            ..item("waiting", None)
        };
        q.save(vec![bad, not_an_object, item("failed", None)]);
        let back = q.load();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].state, "failed");
    }

    #[test]
    fn a_damaged_file_gives_an_empty_queue() {
        let (dir, q) = store();
        let file = dir.path().join("sub").join("queue.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        for junk in [&b"not json"[..], b"{\"a\":1}", b"[1, 2, {\"job\": 3}]", b""] {
            std::fs::write(&file, junk).unwrap();
            assert!(q.load().is_empty());
        }
    }

    #[test]
    fn a_huge_queue_is_cut_and_the_file_is_private() {
        let (dir, q) = store();
        q.save((0..MOST + 50).map(|_| item("waiting", None)).collect());
        assert_eq!(q.load().len(), MOST);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("sub").join("queue.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "only the user may read it");
        }
        let _ = dir;
    }
}
