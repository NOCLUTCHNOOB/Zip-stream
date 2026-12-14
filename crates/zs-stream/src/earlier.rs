//! What an interrupted 7z or RAR extraction left behind, and how a new run uses it.
//!
//! libarchive (RAR, tar) only reads forward, so those formats are never entered in the
//! middle: what a new run can do is keep the files an earlier run finished (the journal lists
//! them, with their sizes and CRCs, and the files are checked on disk) and not write them
//! again. 7z does the same, and in addition continues inside big folders at the places its
//! decoder allows (see `sevenz::resume`), which is why this also hands out the positions the
//! journal holds.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use zs_core::{Result, SourceIdentity};
use zs_sink::{
    check_header, Checkpoint, Journal, JournalEntry, JournalHeader, OpenMode, RelPath, JOURNAL_DIR,
};
use zs_zip::resume::file_crc;
use zs_zip::ExtractOptions;

/// The journal header for an archive of `container` read from `id`. `entries` and `plan_crc`
/// describe the archive's listing when it is known up front (7z), else 0.
pub fn header(container: &str, id: &SourceIdentity, entries: u64, plan_crc: u32) -> JournalHeader {
    JournalHeader {
        v: 1,
        container: container.into(),
        total_len: id.total_len,
        etag: id.etag.clone(),
        last_modified: id.last_modified.clone(),
        entries,
        plan_crc,
    }
}

pub struct Earlier {
    dir: PathBuf,
    /// Set once [`Earlier::start`] ran (never when the caller asked for no journal).
    pub journal: Option<Arc<Journal>>,
    /// How files are opened: over the ones an earlier run left, or fresh.
    pub mode: OpenMode,
    /// Files an earlier run created, which this run may overwrite.
    pub owned: HashSet<String>,
    done: HashMap<(usize, String), (u64, u32)>,
    /// Positions saved inside unfinished files or folders, as the earlier run left them.
    saved: HashMap<usize, Checkpoint>,
    verify: bool,
    had_journal: bool,
}

impl Earlier {
    /// Reads the earlier run's journal (or deletes it for a restart). Fails with
    /// `RemoteChanged` when it belongs to a different archive. Writes nothing.
    pub fn load(opts: &ExtractOptions, header: &JournalHeader) -> Result<Self> {
        let dir = opts.dest.join(JOURNAL_DIR);
        let mut me = Self {
            dir,
            journal: None,
            mode: OpenMode::CreateNew,
            owned: HashSet::new(),
            done: HashMap::new(),
            saved: HashMap::new(),
            verify: false,
            had_journal: false,
        };
        let Some(jo) = &opts.journal else {
            return Ok(me);
        };
        me.verify = jo.verify;
        if jo.restart {
            Journal::discard(&me.dir)?;
            me.mode = OpenMode::Truncate;
        } else if let Some((old, entries, created)) = Journal::load(&me.dir)? {
            check_header(&old, header)?;
            me.owned = created;
            me.had_journal = true;
            me.done = entries
                .into_iter()
                .map(|e| ((e.i, e.name), (e.size, e.crc)))
                .collect();
            me.saved = Journal::checkpoints(&me.dir)?;
        }
        if jo.overwrite {
            me.mode = OpenMode::Truncate;
        } else if me.had_journal {
            me.mode = OpenMode::Resume;
        }
        Ok(me)
    }

    /// Opens the journal for this run: appends to the old one, or starts a new one.
    pub fn start(&mut self, opts: &ExtractOptions, header: &JournalHeader) -> Result<()> {
        let Some(jo) = &opts.journal else {
            return Ok(());
        };
        let journal = if self.had_journal {
            Journal::open_append(&self.dir, jo.durable)?
        } else {
            Journal::create(&self.dir, header, jo.durable)?
        };
        self.journal = Some(Arc::new(journal));
        Ok(())
    }

    /// Whether the journal lists entry `i` as finished and its file is still on disk with the
    /// right size (and, with `verify`, the right CRC).
    pub fn finished(&self, dest: &Path, i: usize, name: &str, size: u64, rel: &RelPath) -> bool {
        self.done
            .get(&(i, name.to_string()))
            .filter(|(s, _)| *s == size)
            .filter(|(_, crc)| {
                let p = dest.join(rel.to_path_buf());
                std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() == size)
                    && (!self.verify || file_crc(&p) == Some(*crc))
            })
            .is_some()
    }

    /// Notes that a file was written completely and checked.
    pub fn record(&self, i: usize, name: &str, size: u64, crc: u32) -> Result<()> {
        if let Some(j) = &self.journal {
            j.append(&JournalEntry {
                i,
                name: name.to_string(),
                size,
                crc,
            })?;
        }
        Ok(())
    }

    /// The run failed or was stopped: push what was recorded to disk.
    pub fn failed(&self) {
        if let Some(j) = &self.journal {
            let _ = j.flush();
        }
    }

    /// The run finished: the journal has done its job.
    pub fn succeeded(self) -> Result<()> {
        if let Some(j) = self.journal {
            match Arc::try_unwrap(j) {
                Ok(j) => j.finish()?,
                Err(_) => Journal::discard(&self.dir)?,
            }
        }
        Ok(())
    }

    /// The positions an earlier run saved (by entry index, or folder key for 7z).
    pub fn saved(&self) -> &HashMap<usize, Checkpoint> {
        &self.saved
    }

    pub fn is_resuming(&self) -> bool {
        self.had_journal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zs_core::Config;
    use zs_sink::SinkOptions;
    use zs_zip::JournalOptions;

    struct Quiet;
    impl zs_core::ProgressSink for Quiet {
        fn on_event(&self, _: zs_core::ProgressEvent) {}
    }

    fn opts(dest: &Path, journal: Option<JournalOptions>) -> ExtractOptions {
        ExtractOptions {
            cfg: Config::default(),
            dest: dest.to_path_buf(),
            sink: SinkOptions::default(),
            progress: Arc::new(Quiet),
            cancel: tokio_util::sync::CancellationToken::new(),
            journal,
            check_space: false,
            password: None,
        }
    }

    fn id(len: u64) -> SourceIdentity {
        SourceIdentity {
            total_len: len,
            etag: Some("\"a\"".into()),
            last_modified: None,
            accepts_ranges: true,
        }
    }

    #[test]
    fn a_run_without_a_journal_starts_fresh_and_writes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let h = header("rar", &id(10), 0, 0);
        let o = opts(d.path(), None);
        let mut e = Earlier::load(&o, &h).unwrap();
        e.start(&o, &h).unwrap();
        assert!(e.journal.is_none());
        assert_eq!(e.mode, OpenMode::CreateNew);
        assert!(!d.path().join(JOURNAL_DIR).exists());
    }

    #[test]
    fn finished_files_come_back_and_a_changed_archive_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let jo = Some(JournalOptions::default());
        let h = header("rar", &id(10), 0, 0);
        let o = opts(d.path(), jo);
        let mut first = Earlier::load(&o, &h).unwrap();
        first.start(&o, &h).unwrap();
        std::fs::write(d.path().join("a.bin"), b"hello").unwrap();
        first.record(0, "a.bin", 5, 1).unwrap();
        first.failed();
        drop(first);

        let mut second = Earlier::load(&o, &h).unwrap();
        assert!(second.is_resuming());
        assert_eq!(second.mode, OpenMode::Resume);
        let rel = zs_sink::sanitize_entry_path("a.bin").unwrap();
        assert!(second.finished(d.path(), 0, "a.bin", 5, &rel));
        assert!(
            !second.finished(d.path(), 1, "a.bin", 5, &rel),
            "other index"
        );
        assert!(
            !second.finished(d.path(), 0, "a.bin", 6, &rel),
            "other size"
        );
        std::fs::write(d.path().join("a.bin"), b"hell").unwrap();
        assert!(
            !second.finished(d.path(), 0, "a.bin", 5, &rel),
            "file cut short"
        );
        second.start(&o, &h).unwrap();
        second.succeeded().unwrap();
        assert!(
            !d.path().join(JOURNAL_DIR).exists(),
            "a clean finish removes the journal"
        );

        // A journal from another archive is refused.
        let mut third = Earlier::load(&o, &h).unwrap();
        third.start(&o, &h).unwrap();
        third.failed();
        drop(third);
        let other = header("rar", &id(11), 0, 0);
        assert!(matches!(
            Earlier::load(&o, &other),
            Err(zs_core::Error::RemoteChanged)
        ));
    }

    #[test]
    fn restart_forgets_the_journal_and_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let h = header("7z", &id(10), 2, 7);
        let o = opts(d.path(), Some(JournalOptions::default()));
        let mut first = Earlier::load(&o, &h).unwrap();
        first.start(&o, &h).unwrap();
        first.record(0, "a", 1, 1).unwrap();
        first.failed();
        drop(first);
        let r = opts(
            d.path(),
            Some(JournalOptions {
                restart: true,
                ..JournalOptions::default()
            }),
        );
        let e = Earlier::load(&r, &h).unwrap();
        assert!(!e.is_resuming());
        assert_eq!(e.mode, OpenMode::Truncate);
    }
}
