//! Runs that were stopped, failed or cut off, kept so they can be continued later.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zs_engine::Fingerprint;

use crate::look::Action;
use crate::run::Job;
use crate::tidy_input;

const KEPT: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unfinished {
    /// The link or path. A link may carry an access token: the file is private to the user.
    pub input: String,
    pub action: Action,
    pub dest: String,
    /// "Replace files that are already there" was on.
    #[serde(default)]
    pub replace: bool,
    /// Pieces of the file, to recognise it behind a new link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<Fingerprint>,
}

impl Unfinished {
    pub(crate) fn of(job: &Job) -> Self {
        Self {
            input: tidy_input(&job.input).to_string(),
            action: job.action,
            dest: tidy_input(&job.dest).to_string(),
            replace: job.replace,
            fingerprint: None,
        }
    }

    /// Whether there is something on disk that running it again would continue.
    pub(crate) fn resumable(&self) -> bool {
        match self.action {
            Action::Extract => Path::new(&self.dest).join(".zipstream").is_dir(),
            Action::Download => Path::new(&format!("{}.zsj", self.dest)).is_file(),
        }
    }

    fn same_place(&self, other: &Self) -> bool {
        self.action == other.action && self.dest == other.dest
    }
}

/// The list, in one small file.
#[derive(Clone, Debug)]
pub struct Saved {
    file: PathBuf,
}

impl Saved {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    fn read(&self) -> Vec<Unfinished> {
        std::fs::read(&self.file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Newest first, leaving out what can no longer be continued.
    pub fn list(&self) -> Vec<Unfinished> {
        let mut items = self.read();
        items.retain(Unfinished::resumable);
        items
    }

    pub(crate) fn get(&self, like: &Unfinished) -> Option<Unfinished> {
        self.read().into_iter().find(|i| i.same_place(like))
    }

    pub(crate) fn put(&self, item: Unfinished) {
        let mut items = self.read();
        items.retain(|i| !i.same_place(&item));
        items.insert(0, item);
        items.truncate(KEPT);
        self.write(&items);
    }

    /// Forgets it. The files stay where they are.
    pub fn remove(&self, item: &Unfinished) {
        let mut items = self.read();
        items.retain(|i| !i.same_place(item));
        self.write(&items);
    }

    /// Failing to remember must not fail the run itself.
    fn write(&self, items: &[Unfinished]) {
        let Ok(json) = serde_json::to_vec_pretty(items) else {
            return;
        };
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let temp = self.file.with_extension("tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let written = options
            .open(&temp)
            .and_then(|mut f| std::io::Write::write_all(&mut f, &json));
        if written.is_ok() {
            let _ = std::fs::rename(&temp, &self.file);
        }
    }
}

/// The biggest half-written file of an extraction in `dest` that a later run continues, from
/// the positions the extractor saved in its journal.
pub(crate) fn kept_inside_file(dest: &Path) -> Option<crate::explain::Kept> {
    let text = std::fs::read_to_string(dest.join(".zipstream").join("journal.jsonl")).ok()?;
    let mut saved: std::collections::HashMap<u64, (String, u64)> = std::collections::HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let (Some(part), Some(name), Some(len)) = (
            v.get("part").and_then(|x| x.as_u64()),
            v.get("name").and_then(|x| x.as_str()),
            v.get("len").and_then(|x| x.as_u64()),
        ) {
            saved.insert(part, (name.to_string(), len));
        } else if let Some(done) = v.get("i").and_then(|x| x.as_u64()) {
            // The entry was finished after all.
            saved.remove(&done);
        }
    }
    saved
        .into_values()
        .filter(|(name, _)| dest.join(format!("{name}.zspart")).is_file())
        .max_by_key(|(_, len)| *len)
        .map(|(name, bytes)| crate::explain::Kept {
            name: name.rsplit('/').next().unwrap_or(&name).to_string(),
            bytes,
        })
}
