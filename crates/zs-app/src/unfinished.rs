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
        if let Ok(json) = serde_json::to_vec_pretty(items) {
            write_private(&self.file, &json);
        }
    }
}

/// Writes a small file only the user can read, replacing the old one in one step. Links in it
/// may carry access tokens. A failure is ignored: remembering must never fail a run.
pub(crate) fn write_private(file: &Path, bytes: &[u8]) {
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let temp = file.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(&temp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, bytes));
    if written.is_ok() {
        let _ = std::fs::rename(&temp, file);
    }
}

/// The biggest half-written file of an extraction in `dest`: how far a later run continues it
/// (from the positions saved in the extractor's journal), or how far it got if nothing is saved.
pub(crate) fn kept_inside_file(dest: &Path) -> Option<crate::explain::Kept> {
    let text =
        std::fs::read_to_string(dest.join(".zipstream").join("journal.jsonl")).unwrap_or_default();
    // Entry -> (file on disk, how far it got, the file is a zstd entry's compressed data).
    let mut saved: std::collections::HashMap<u64, (String, u64, bool)> =
        std::collections::HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let (Some(part), Some(name), Some(len)) = (
            v.get("part").and_then(|x| x.as_u64()),
            v.get("name").and_then(|x| x.as_str()),
            v.get("len").and_then(|x| x.as_u64()),
        ) {
            let path = v
                .get("path")
                .and_then(|x| x.as_str())
                .filter(|p| !p.is_empty());
            let cache = v.get("cache").and_then(|x| x.as_bool()).unwrap_or(false);
            saved.insert(part, (path.unwrap_or(name).to_string(), len, cache));
        } else if let Some(done) = v.get("i").and_then(|x| x.as_u64()) {
            // The entry was finished after all.
            saved.remove(&done);
        }
    }
    let shown = |name: &str| name.rsplit('/').next().unwrap_or(name).to_string();
    let best = saved
        .into_values()
        .filter(|(path, _, cache)| {
            let suffix = if *cache { "zscache" } else { "zspart" };
            dest.join(format!("{path}.{suffix}")).is_file()
        })
        .map(|(path, len, _)| (path, len))
        .max_by_key(|(_, len)| *len);
    if let Some((path, bytes)) = best {
        return Some(crate::explain::Kept {
            name: shown(&path),
            bytes,
            saved: true,
        });
    }
    // Nothing saved yet: the biggest partial file, to say how far it got.
    let mut biggest: Option<(String, u64)> = None;
    let mut dirs = vec![(dest.to_path_buf(), 0u8)];
    while let Some((dir, depth)) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if meta.is_dir() && depth < 8 && name != ".zipstream" {
                dirs.push((path, depth + 1));
            } else if meta.is_file() && name.ends_with(".zspart") {
                let size = meta.len();
                if biggest.as_ref().is_none_or(|(_, b)| size > *b) {
                    biggest = Some((name.trim_end_matches(".zspart").to_string(), size));
                }
            }
        }
    }
    biggest.map(|(name, bytes)| crate::explain::Kept {
        name,
        bytes,
        saved: false,
    })
}

#[cfg(test)]
mod secret_tests {
    use super::*;

    #[test]
    fn a_password_is_never_written_to_the_list() {
        let job: Job = serde_json::from_str(
            r#"{"input":"http://h/a.zip","action":"extract","dest":"/d","replace":false,
                "password":"hunter2-the-password"}"#,
        )
        .unwrap();
        assert!(
            !format!("{job:?}").contains("hunter2"),
            "Debug must hide it"
        );
        let saved = serde_json::to_string(&Unfinished::of(&job)).unwrap();
        assert!(!saved.contains("hunter2"), "{saved}");
        assert!(!saved.contains("password"), "{saved}");
        let dir = tempfile::tempdir().unwrap();
        let list = Saved::new(dir.path().join("unfinished.json"));
        list.put(Unfinished::of(&job));
        let on_disk = std::fs::read_to_string(dir.path().join("unfinished.json")).unwrap();
        assert!(!on_disk.contains("hunter2"), "{on_disk}");
    }
}

#[cfg(test)]
mod kept_tests {
    use super::kept_inside_file;

    #[test]
    fn says_how_far_a_half_written_file_got() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("a/b")).unwrap();
        std::fs::write(d.path().join("a/b/x.bin.zspart"), vec![0u8; 5]).unwrap();
        std::fs::write(d.path().join("a/b/small.zspart"), vec![0u8; 2]).unwrap();
        let k = kept_inside_file(d.path()).unwrap();
        assert_eq!((k.name.as_str(), k.bytes, k.saved), ("x.bin", 5, false));

        // With a saved position it reports that, by the name the file has on disk.
        std::fs::create_dir_all(d.path().join(".zipstream")).unwrap();
        std::fs::write(
            d.path().join(".zipstream/journal.jsonl"),
            "{\"v\":1}\n{\"part\":3,\"name\":\"A:b/x.bin\",\"path\":\"a/b/x.bin\",\"len\":4}\n",
        )
        .unwrap();
        let k = kept_inside_file(d.path()).unwrap();
        assert_eq!((k.name.as_str(), k.bytes, k.saved), ("x.bin", 4, true));

        // A zstd file keeps its compressed data instead.
        std::fs::write(d.path().join("a/b/y.bin.zscache"), vec![0u8; 9]).unwrap();
        std::fs::write(
            d.path().join(".zipstream/journal.jsonl"),
            "{\"part\":4,\"name\":\"y.bin\",\"path\":\"a/b/y.bin\",\"len\":7,\"cache\":true}\n",
        )
        .unwrap();
        let k = kept_inside_file(d.path()).unwrap();
        assert_eq!((k.name.as_str(), k.bytes, k.saved), ("y.bin", 7, true));
        std::fs::remove_file(d.path().join("a/b/y.bin.zscache")).unwrap();

        // A file that was finished later is no longer kept.
        std::fs::write(
            d.path().join(".zipstream/journal.jsonl"),
            "{\"part\":3,\"name\":\"n\",\"path\":\"a/b/x.bin\",\"len\":4}\n{\"i\":3,\"name\":\"n\",\"size\":1,\"crc\":1}\n",
        )
        .unwrap();
        assert!(kept_inside_file(d.path()).is_some_and(|k| !k.saved));
        assert!(kept_inside_file(&d.path().join("nothing")).is_none());
    }
}
