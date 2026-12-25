//! The destination root and per-entry writers. Files are written straight to their final
//! names, and a writer that is dropped unfinished removes its file. The exception is a big
//! file that can be continued after a restart: it is written as `<name>.zspart`, renamed
//! when complete, and kept once a position in it has been saved.
//!
//! Every file-system operation goes through a `cap_std::fs::Dir` opened on the root, so the
//! kernel (openat2/`RESOLVE_BENEATH` or an equivalent walk) keeps it inside the root even if
//! a path component is swapped for a symlink after our own check. The check in
//! `checked_path` stays as the first line of defence: it gives a clear `UnsafePath` error
//! and refuses symlinks that would stay inside the root as well.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, File, OpenOptions};
use zs_core::{Error, Result};

use crate::journal::{Journal, CACHE_SUFFIX, PARTIAL_SUFFIX};
use crate::path::RelPath;

#[derive(Clone, Debug)]
pub struct SinkOptions {
    /// Reject a second entry whose name differs only by case (and exact duplicates).
    pub detect_case_collisions: bool,
    /// A file that must never be overwritten: the local archive being extracted, which a
    /// resumed or restarted run could otherwise truncate while reading it.
    pub protect: Option<PathBuf>,
}

impl Default for SinkOptions {
    fn default() -> Self {
        Self {
            detect_case_collisions: true,
            protect: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Fails if the file already exists.
    CreateNew,
    /// Resuming: truncate a file the earlier run created (see `DestRoot::tracking`) or an
    /// empty one; any other existing file makes this fail, as with `CreateNew`.
    Resume,
    /// The user asked to start over: truncate an existing regular file.
    Truncate,
}

pub struct DestRoot {
    root: PathBuf,
    dir: Arc<Dir>,
    seen: Mutex<HashSet<String>>,
    opts: SinkOptions,
    /// Where newly created files are recorded. Weak, so the journal's owner can still
    /// close it while this root is alive.
    journal: Weak<Journal>,
    /// Files an earlier run created, which `OpenMode::Resume` may overwrite.
    owned: HashSet<String>,
}

impl DestRoot {
    /// Creates the root if needed and canonicalises it once.
    pub fn new(root: &Path, opts: SinkOptions) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        let dir = Dir::open_ambient_dir(&root, ambient_authority())?;
        Ok(Self {
            root,
            dir: Arc::new(dir),
            seen: Mutex::new(HashSet::new()),
            opts,
            journal: Weak::new(),
            owned: HashSet::new(),
        })
    }

    /// Records every file created from now on in `journal`, and lets `OpenMode::Resume`
    /// overwrite the files in `owned`.
    pub fn tracking(mut self, journal: Option<&Arc<Journal>>, owned: HashSet<String>) -> Self {
        self.journal = journal.map_or_else(Weak::new, Arc::downgrade);
        self.owned = owned;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Joins `rel` onto the root, checks containment and refuses to pass through a symlink
    /// (every existing ancestor is inspected with `symlink_metadata`).
    fn checked_path(&self, rel: &RelPath) -> Result<PathBuf> {
        let mut cur = self.root.clone();
        for c in rel.components() {
            cur.push(c);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => {
                    return Err(Error::UnsafePath(format!(
                        "{} passes through a symlink",
                        rel.to_unix_string()
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Nothing below this point exists yet: append the rest unchecked.
                }
                Err(e) => return Err(e.into()),
            }
        }
        if !cur.starts_with(&self.root) {
            return Err(Error::UnsafePath(format!(
                "{} escapes the destination",
                rel.to_unix_string()
            )));
        }
        Ok(cur)
    }

    /// Full check for a file entry: containment, symlink parents and name collisions.
    pub fn resolve_file(&self, rel: &RelPath) -> Result<PathBuf> {
        let path = self.checked_path(rel)?;
        if self.opts.detect_case_collisions {
            let key = rel.to_unix_string().to_lowercase();
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.insert(key) {
                return Err(Error::UnsafePath(format!(
                    "case collision or duplicate entry: {}",
                    rel.to_unix_string()
                )));
            }
        }
        Ok(path)
    }

    /// Same file by identity (so also through a hard link or a differently spelled name).
    fn is_protected(&self, path: &Path) -> bool {
        self.opts
            .protect
            .as_ref()
            .is_some_and(|p| same_file::is_same_file(path, p).unwrap_or(false))
    }

    pub fn create_dir(&self, rel: &RelPath, mode: Option<u32>) -> Result<()> {
        self.checked_path(rel)?;
        let rel_path = rel.to_path_buf();
        self.dir.create_dir_all(&rel_path)?;
        #[cfg(unix)]
        if let Some(m) = mode {
            use cap_std::fs::PermissionsExt;
            // Keep owner rwx so later entries can still be written into the directory.
            let perms = cap_std::fs::Permissions::from_mode((m & 0o777) | 0o700);
            self.dir.set_permissions(&rel_path, perms)?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(())
    }

    /// Opens a new file entry. `expected` is the declared size when known: writing past it
    /// is an error, and `finish` insists on it.
    pub fn create_file(
        &self,
        rel: &RelPath,
        expected: Option<u64>,
        mode: OpenMode,
    ) -> Result<EntryWriter> {
        let path = self.resolve_file(rel)?;
        let rel_path = rel.to_path_buf();
        if let Some(parent) = rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.dir.create_dir_all(parent)?;
        }
        let name = rel.to_unix_string();
        let mode = match mode {
            OpenMode::Resume if self.may_resume(&name, &rel_path, expected) => OpenMode::Truncate,
            OpenMode::Resume => OpenMode::CreateNew,
            other => other,
        };
        let mut oo = OpenOptions::new();
        oo.write(true);
        match mode {
            OpenMode::Resume | OpenMode::CreateNew => {
                oo.create_new(true);
            }
            OpenMode::Truncate => {
                if let Ok(m) = self.dir.symlink_metadata(&rel_path) {
                    if !m.file_type().is_file() {
                        return Err(Error::UnsafePath(format!(
                            "{} exists and is not a regular file",
                            rel.to_unix_string()
                        )));
                    }
                }
                if self.is_protected(&path) {
                    return Err(Error::UnsafePath(format!(
                        "{} would overwrite the archive being extracted; choose another folder",
                        rel.to_unix_string()
                    )));
                }
                self.make_writable(&rel_path);
                oo.create(true).truncate(true);
            }
        }
        let file = self.dir.open_with(&rel_path, &oo).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                already_exists(&name)
            } else {
                e
            }
        })?;
        let writer = EntryWriter {
            final_rel: None,
            keep: false,
            file: Some(file),
            dir: self.dir.clone(),
            rel: rel_path,
            path,
            name: rel.to_unix_string(),
            written: 0,
            hasher: crc32fast::Hasher::new(),
            expected,
            finished: false,
            journal: self.journal.clone(),
        };
        // After the writer exists: if this fails, dropping it removes the new file.
        if let Some(journal) = self.journal.upgrade() {
            if !self.owned.contains(&writer.name) {
                journal.created(&writer.name)?;
            }
        }
        Ok(writer)
    }

    /// Whether the file `rel` may be written under this mode, judged before the work is
    /// done and again before the result is moved there.
    fn check_target(
        &self,
        rel: &RelPath,
        path: &Path,
        expected: Option<u64>,
        mode: OpenMode,
    ) -> Result<()> {
        let name = rel.to_unix_string();
        let rel_path = rel.to_path_buf();
        let found = match self.dir.symlink_metadata(&rel_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if !found.file_type().is_file() {
            return Err(Error::UnsafePath(format!(
                "{name} exists and is not a regular file"
            )));
        }
        match mode {
            OpenMode::Resume if self.may_resume(&name, &rel_path, expected) => {}
            OpenMode::Truncate => {}
            _ => return Err(already_exists(&name).into()),
        }
        if self.is_protected(path) {
            return Err(Error::UnsafePath(format!(
                "{name} would overwrite the archive being extracted; choose another folder"
            )));
        }
        Ok(())
    }

    /// Like [`Self::create_file`], writing to `<name>.zspart` until `finish`.
    pub fn create_partial(
        &self,
        rel: &RelPath,
        expected: Option<u64>,
        mode: OpenMode,
    ) -> Result<EntryWriter> {
        let path = self.resolve_file(rel)?;
        self.check_target(rel, &path, expected, mode)?;
        let working = rel.with_suffix(PARTIAL_SUFFIX);
        let mut writer = self.create_file(&working, expected, mode)?;
        writer.final_rel = Some((
            rel.clone(),
            mode,
            self.owned.contains(&rel.to_unix_string()),
        ));
        writer.name = rel.to_unix_string();
        Ok(writer)
    }

    /// If `<name>.zspart` still starts with `len` bytes of CRC `crc`, returns its last
    /// (up to) `tail` bytes of those; `None` if the file cannot be continued.
    pub fn check_partial(
        &self,
        rel: &RelPath,
        len: u64,
        crc: u32,
        tail: usize,
    ) -> Result<Option<Vec<u8>>> {
        self.check_working(&rel.with_suffix(PARTIAL_SUFFIX), len, crc, tail)
    }

    /// Whether `<name>.zscache` still starts with `len` bytes of CRC `crc`.
    pub fn check_cache(&self, rel: &RelPath, len: u64, crc: u32) -> Result<bool> {
        Ok(self
            .check_working(&rel.with_suffix(CACHE_SUFFIX), len, crc, 0)?
            .is_some())
    }

    fn check_working(
        &self,
        working: &RelPath,
        len: u64,
        crc: u32,
        tail: usize,
    ) -> Result<Option<Vec<u8>>> {
        self.checked_path(working)?;
        let rel_path = working.to_path_buf();
        let usable = self
            .dir
            .symlink_metadata(&rel_path)
            .is_ok_and(|m| m.is_file() && m.len() >= len);
        if !usable {
            return Ok(None);
        }
        let mut file = self.dir.open(&rel_path)?;
        let mut hasher = crc32fast::Hasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut left = len;
        while left > 0 {
            let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            file.read_exact(&mut buf[..want])?;
            hasher.update(&buf[..want]);
            left -= want as u64;
        }
        if hasher.finalize() != crc {
            return Ok(None);
        }
        let mut last = vec![0u8; tail.min(usize::try_from(len).unwrap_or(usize::MAX))];
        file.seek(SeekFrom::Start(len - last.len() as u64))?;
        file.read_exact(&mut last)?;
        Ok(Some(last))
    }

    /// Continues a file that [`Self::check_partial`] accepted for the same `len` and `crc`.
    pub fn continue_partial(
        &self,
        rel: &RelPath,
        expected: Option<u64>,
        mode: OpenMode,
        len: u64,
        crc: u32,
    ) -> Result<EntryWriter> {
        let path = self.resolve_file(rel)?;
        self.check_target(rel, &path, expected, mode)?;
        let working = rel.with_suffix(PARTIAL_SUFFIX);
        let ours = Some((
            rel.clone(),
            mode,
            self.owned.contains(&rel.to_unix_string()),
        ));
        self.reopen(&working, path, ours, expected, len, crc)
    }

    /// Continues `<name>.zscache` (see [`Self::check_cache`]). Nothing is renamed at the end.
    pub fn continue_cache(&self, rel: &RelPath, len: u64, crc: u32) -> Result<EntryWriter> {
        let working = rel.with_suffix(CACHE_SUFFIX);
        let path = self.resolve_file(&working)?;
        self.reopen(&working, path, None, None, len, crc)
    }

    /// Starts `<name>.zscache`, which holds an entry's compressed data while it is decoded.
    pub fn create_cache(&self, rel: &RelPath, mode: OpenMode) -> Result<EntryWriter> {
        let working = rel.with_suffix(CACHE_SUFFIX);
        // A cache is deleted when its entry is done, so never take over a file that cannot
        // be one of ours: ours begins like a zstd frame.
        let mode = match mode {
            OpenMode::Truncate if !self.may_be_cache(&working) => OpenMode::CreateNew,
            other => other,
        };
        self.create_file(&working, None, mode)
    }

    /// Missing, empty, or starting with a zstd (or zstd skippable) frame magic.
    fn may_be_cache(&self, working: &RelPath) -> bool {
        let Ok(mut file) = self.dir.open(working.to_path_buf()) else {
            return true;
        };
        let mut head = [0u8; 4];
        match file.read(&mut head) {
            Ok(0) => true,
            Ok(4) => {
                let magic = u32::from_le_bytes(head);
                magic == 0xFD2F_B528 || magic & 0xFFFF_FFF0 == 0x184D_2A50
            }
            _ => false,
        }
    }

    /// A reader over the start of `<name>.zscache`.
    pub fn open_cache(&self, rel: &RelPath) -> Result<cap_std::fs::File> {
        let working = rel.with_suffix(CACHE_SUFFIX);
        self.checked_path(&working)?;
        Ok(self.dir.open(working.to_path_buf())?)
    }

    /// Deletes a leftover `<name>.zspart` once the entry exists under its real name.
    pub fn remove_partial(&self, rel: &RelPath) {
        let working = rel.with_suffix(PARTIAL_SUFFIX);
        if !self.owned.contains(&working.to_unix_string()) {
            return;
        }
        if self.dir.remove_file(working.to_path_buf()).is_ok() {
            if let Some(journal) = self.journal.upgrade() {
                let _ = journal.removed(&working.to_unix_string());
            }
        }
    }

    /// Deletes `<name>.zscache` once the entry is done.
    pub fn remove_cache(&self, rel: &RelPath) {
        let working = rel.with_suffix(CACHE_SUFFIX);
        if self.dir.remove_file(working.to_path_buf()).is_ok() {
            if let Some(journal) = self.journal.upgrade() {
                let _ = journal.removed(&working.to_unix_string());
            }
        }
    }

    fn reopen(
        &self,
        working: &RelPath,
        path: PathBuf,
        final_rel: Option<(RelPath, OpenMode, bool)>,
        expected: Option<u64>,
        len: u64,
        crc: u32,
    ) -> Result<EntryWriter> {
        let working_path = self.checked_path(working)?;
        if self.is_protected(&working_path) {
            return Err(Error::UnsafePath(format!(
                "{} is the archive being extracted",
                working.to_unix_string()
            )));
        }
        let rel_path = working.to_path_buf();
        self.make_writable(&rel_path);
        let mut oo = OpenOptions::new();
        oo.write(true);
        let mut file = self.dir.open_with(&rel_path, &oo)?;
        // Whatever came after the saved position is written again.
        file.set_len(len)?;
        file.seek(SeekFrom::Start(len))?;
        let name = final_rel
            .as_ref()
            .map_or_else(|| working.to_unix_string(), |(r, _, _)| r.to_unix_string());
        Ok(EntryWriter {
            final_rel,
            keep: true,
            file: Some(file),
            dir: self.dir.clone(),
            rel: rel_path,
            path,
            name,
            written: len,
            hasher: crc32fast::Hasher::new_with_initial_len(crc, len),
            expected,
            finished: false,
            journal: self.journal.clone(),
        })
    }

    /// A file we are about to write again may carry a read-only mode from the archive.
    fn make_writable(&self, rel_path: &Path) {
        #[cfg(unix)]
        if let Ok(m) = self.dir.symlink_metadata(rel_path) {
            use cap_std::fs::{MetadataExt, Permissions, PermissionsExt};
            if m.is_file() && m.mode() & 0o200 == 0 {
                // If this fails, the open that follows says why.
                let perms = Permissions::from_mode((m.mode() & 0o777) | 0o200);
                let _ = self.dir.set_permissions(rel_path, perms);
            }
        }
        #[cfg(not(unix))]
        let _ = rel_path;
    }

    fn may_resume(&self, name: &str, rel_path: &Path, expected: Option<u64>) -> bool {
        let empty = self
            .dir
            .symlink_metadata(rel_path)
            .is_ok_and(|m| m.is_file() && m.len() == 0);
        // An empty entry is never half-written, so content in its place is not ours.
        empty || (expected != Some(0) && self.owned.contains(name))
    }
}

pub struct EntryWriter {
    /// For a file written under a working name: where it belongs, the mode that decides
    /// what may be there, and whether an earlier run created a file of that name.
    final_rel: Option<(RelPath, OpenMode, bool)>,
    /// A saved position exists: do not delete the unfinished file.
    keep: bool,
    file: Option<File>,
    dir: Arc<Dir>,
    /// Path relative to the root, which is what every operation uses.
    rel: PathBuf,
    /// Absolute path, for display and for callers that read the file back.
    path: PathBuf,
    name: String,
    written: u64,
    hasher: crc32fast::Hasher,
    expected: Option<u64>,
    finished: bool,
    journal: Weak<Journal>,
}

impl EntryWriter {
    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends data. Writing past the declared size gives `LimitExceeded` (the partial file
    /// is removed when the writer is dropped).
    pub fn write_all(&mut self, b: &[u8]) -> Result<()> {
        let new_total = self.written.saturating_add(b.len() as u64);
        if matches!(self.expected, Some(exp) if new_total > exp) {
            return Err(Error::LimitExceeded(format!(
                "{} wrote past its declared size of {} bytes",
                self.name,
                self.expected.unwrap_or(0)
            )));
        }
        let file = self.file.as_mut().ok_or(Error::Cancelled)?;
        file.write_all(b)?;
        self.hasher.update(b);
        self.written = new_total;
        Ok(())
    }

    /// Returns the length and CRC32 of what was written so far, to be recorded, and from now
    /// on keeps an unfinished file. With `sync` the data is forced to disk first; without it
    /// a power cut can lose the tail, which the CRC check before continuing notices.
    pub fn save_position(&mut self, sync: bool) -> Result<(u64, u32)> {
        let file = self.file.as_mut().ok_or(Error::Cancelled)?;
        if sync {
            file.sync_data()?;
        }
        self.keep = true;
        Ok((self.written, self.hasher.clone().finalize()))
    }

    /// The content turned out to be bad: delete it even though a position was saved.
    pub fn discard(mut self) {
        self.keep = false;
    }

    /// Verifies size and CRC, then applies mtime and permissions. On any mismatch the file is
    /// deleted and an error returned. Returns the number of bytes written.
    pub fn finish(
        mut self,
        expected_crc: Option<u32>,
        mtime: Option<SystemTime>,
        mode: Option<u32>,
    ) -> Result<u64> {
        if let Some(exp) = self.expected {
            if self.written != exp {
                self.keep = false;
                return Err(Error::Corrupt(format!(
                    "{}: expected {exp} bytes, got {}",
                    self.name, self.written
                )));
            }
        }
        if let Some(want) = expected_crc {
            if self.hasher.clone().finalize() != want {
                self.keep = false;
                return Err(Error::CrcMismatch {
                    path: self.name.clone(),
                });
            }
        }
        if let Some(f) = self.file.take() {
            let mut f = f.into_std();
            f.flush()?;
            // Durable runs: the data is on disk before the journal says the file is done.
            if self.journal.upgrade().is_some_and(|j| j.is_durable()) {
                f.sync_data()?;
            }
            if let Some(t) = mtime {
                f.set_modified(t)?;
            }
            #[cfg(unix)]
            if let Some(m) = mode {
                use std::os::unix::fs::PermissionsExt;
                // setuid, setgid and sticky bits are never applied.
                f.set_permissions(std::fs::Permissions::from_mode(m & 0o777))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
        }
        if let Some((target, open, ours)) = self.final_rel.take() {
            self.move_to(&target, open, ours)?;
        }
        self.finished = true;
        Ok(self.written)
    }
}

impl EntryWriter {
    /// Gives a complete working file its real name.
    fn move_to(&mut self, target: &RelPath, mode: OpenMode, was_ours: bool) -> Result<()> {
        let name = target.to_unix_string();
        let to = target.to_path_buf();
        if let Ok(found) = self.dir.symlink_metadata(&to) {
            // It may have appeared while we were writing.
            let ours = found.is_file() && (found.len() == 0 || was_ours);
            if !(mode == OpenMode::Truncate && found.is_file())
                && !(mode == OpenMode::Resume && ours)
            {
                // Keep the finished data under its working name.
                self.keep = true;
                return Err(already_exists(&name).into());
            }
        }
        let journal = self.journal.upgrade();
        // Before the rename: if we are killed right after it, the file is known as ours.
        if let Some(j) = &journal {
            j.created(&name)?;
        }
        self.dir.rename(&self.rel, &self.dir, &to)?;
        if let Some(j) = &journal {
            j.removed(&format!("{name}{PARTIAL_SUFFIX}"))?;
        }
        Ok(())
    }
}

fn already_exists(name: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "{name} already exists in the destination; \
             choose another folder, or restart to overwrite"
        ),
    )
}

impl Drop for EntryWriter {
    fn drop(&mut self) {
        if !self.finished && !self.keep {
            drop(self.file.take());
            if self.dir.remove_file(&self.rel).is_ok() {
                if let Some(journal) = self.journal.upgrade() {
                    // `rel` is the working name for a partial file.
                    let name = self.rel.to_string_lossy().replace('\\', "/");
                    let _ = journal.removed(&name);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::sanitize_entry_path_with;

    fn rel(s: &str) -> RelPath {
        sanitize_entry_path_with(s, false).unwrap()
    }

    fn root() -> (tempfile::TempDir, DestRoot) {
        let d = tempfile::tempdir().unwrap();
        let r = DestRoot::new(&d.path().join("out"), SinkOptions::default()).unwrap();
        (d, r)
    }

    fn crc(b: &[u8]) -> u32 {
        crc32fast::hash(b)
    }

    #[test]
    fn writes_file_with_parents_and_verifies_crc() {
        let (_d, r) = root();
        let mut w = r
            .create_file(&rel("a/b/c.txt"), Some(5), OpenMode::CreateNew)
            .unwrap();
        w.write_all(b"he").unwrap();
        w.write_all(b"llo").unwrap();
        assert_eq!(w.finish(Some(crc(b"hello")), None, None).unwrap(), 5);
        assert_eq!(std::fs::read(r.root().join("a/b/c.txt")).unwrap(), b"hello");
    }

    #[test]
    fn create_new_fails_on_existing_and_truncate_succeeds() {
        let (_d, r) = root();
        std::fs::write(r.root().join("f"), b"old old old").unwrap();
        assert!(r.create_file(&rel("f"), None, OpenMode::CreateNew).is_err());
        assert_eq!(
            std::fs::read(r.root().join("f")).unwrap(),
            b"old old old",
            "untouched"
        );

        let r2 = DestRoot::new(r.root(), SinkOptions::default()).unwrap();
        let mut w = r2
            .create_file(&rel("f"), Some(3), OpenMode::Truncate)
            .unwrap();
        w.write_all(b"new").unwrap();
        w.finish(None, None, None).unwrap();
        assert_eq!(std::fs::read(r.root().join("f")).unwrap(), b"new");
    }

    #[test]
    fn size_mismatch_deletes_the_file() {
        let (_d, r) = root();
        let mut w = r
            .create_file(&rel("f"), Some(10), OpenMode::CreateNew)
            .unwrap();
        w.write_all(b"short").unwrap();
        assert!(matches!(w.finish(None, None, None), Err(Error::Corrupt(_))));
        assert!(!r.root().join("f").exists());
    }

    #[test]
    fn crc_mismatch_deletes_the_file() {
        let (_d, r) = root();
        let mut w = r
            .create_file(&rel("f"), Some(3), OpenMode::CreateNew)
            .unwrap();
        w.write_all(b"abc").unwrap();
        let e = w.finish(Some(crc(b"abd")), None, None).unwrap_err();
        assert!(
            matches!(e, Error::CrcMismatch { ref path } if path == "f"),
            "{e:?}"
        );
        assert!(!r.root().join("f").exists());
    }

    #[test]
    fn writing_past_declared_size_is_a_limit_error() {
        let (_d, r) = root();
        let mut w = r
            .create_file(&rel("f"), Some(4), OpenMode::CreateNew)
            .unwrap();
        w.write_all(b"abcd").unwrap();
        assert!(matches!(w.write_all(b"e"), Err(Error::LimitExceeded(_))));
        assert_eq!(w.written(), 4);
        drop(w);
        assert!(
            !r.root().join("f").exists(),
            "dropped unfinished writer cleans up"
        );
    }

    #[test]
    fn unknown_size_has_no_limit_but_still_checks_crc() {
        let (_d, r) = root();
        let mut w = r.create_file(&rel("g"), None, OpenMode::CreateNew).unwrap();
        w.write_all(&vec![7u8; 100_000]).unwrap();
        assert_eq!(
            w.finish(Some(crc(&vec![7u8; 100_000])), None, None)
                .unwrap(),
            100_000
        );
    }

    #[test]
    fn case_collision_and_duplicates_are_rejected() {
        let (_d, r) = root();
        r.create_file(&rel("Dir/File.txt"), None, OpenMode::CreateNew)
            .unwrap()
            .finish(None, None, None)
            .unwrap();
        for name in ["dir/file.TXT", "Dir/File.txt"] {
            let e = r
                .create_file(&rel(name), None, OpenMode::CreateNew)
                .err()
                .unwrap();
            assert!(
                matches!(e, Error::UnsafePath(m) if m.contains("collision")),
                "{name}"
            );
        }
    }

    #[test]
    fn mtime_is_applied() {
        let (_d, r) = root();
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        let mut w = r.create_file(&rel("f"), None, OpenMode::CreateNew).unwrap();
        w.write_all(b"x").unwrap();
        w.finish(None, Some(t), None).unwrap();
        assert_eq!(
            std::fs::metadata(r.root().join("f"))
                .unwrap()
                .modified()
                .unwrap(),
            t
        );
    }

    #[test]
    fn directories_are_created_idempotently() {
        let (_d, r) = root();
        r.create_dir(&rel("x/y"), None).unwrap();
        r.create_dir(&rel("x/y"), None).unwrap();
        assert!(r.root().join("x/y").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn setuid_setgid_sticky_are_stripped_and_mode_applied() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, r) = root();
        let mut w = r.create_file(&rel("f"), None, OpenMode::CreateNew).unwrap();
        w.write_all(b"x").unwrap();
        w.finish(None, None, Some(0o107755)).unwrap();
        let m = std::fs::metadata(r.root().join("f"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o7777, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn restrictive_directory_mode_keeps_owner_access() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, r) = root();
        r.create_dir(&rel("ro"), Some(0o040555)).unwrap();
        let m = std::fs::metadata(r.root().join("ro"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o777, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_parent_escape_is_rejected() {
        let (d, r) = root();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, r.root().join("link")).unwrap();
        let e = r
            .create_file(&rel("link/evil.txt"), None, OpenMode::CreateNew)
            .err()
            .unwrap();
        assert!(matches!(e, Error::UnsafePath(_)), "{e:?}");
        assert!(!outside.join("evil.txt").exists());
        assert!(matches!(
            r.create_dir(&rel("link/sub"), None),
            Err(Error::UnsafePath(_))
        ));
        // A symlink as the final component is refused too (Truncate would follow it).
        std::os::unix::fs::symlink(outside.join("target"), r.root().join("final")).unwrap();
        assert!(r
            .create_file(&rel("final"), None, OpenMode::Truncate)
            .is_err());
        assert!(!outside.join("target").exists());
    }

    /// The check-then-use race: another process swaps a directory for a symlink to the
    /// outside while files are being created. The pre-check can lose that race; the
    /// cap-std handle must make it harmless.
    #[cfg(unix)]
    #[test]
    fn swapping_a_directory_for_a_symlink_never_writes_outside() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("out");
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let r = DestRoot::new(
            &out,
            SinkOptions {
                detect_case_collisions: false,
                ..SinkOptions::default()
            },
        )
        .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let (stop, out, outside) = (stop.clone(), out.clone(), outside.clone());
            std::thread::spawn(move || {
                let sub = out.join("sub");
                while !stop.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_dir_all(&sub);
                    let _ = std::os::unix::fs::symlink(&outside, &sub);
                    let _ = std::fs::remove_file(&sub);
                    let _ = std::fs::create_dir(&sub);
                }
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        let mut i = 0;
        while std::time::Instant::now() < deadline {
            i += 1;
            let name = format!("sub/f{i}");
            if let Ok(mut w) = r.create_file(&rel(&name), None, OpenMode::CreateNew) {
                let _ = w.write_all(b"data");
                let _ = w.finish(None, None, None);
            }
        }
        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();
        let leaked: Vec<_> = std::fs::read_dir(&outside).unwrap().collect();
        assert!(leaked.is_empty(), "{} files escaped", leaked.len());
        assert!(i > 100, "the loop ran only {i} times");
    }
}
