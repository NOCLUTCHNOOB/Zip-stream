//! The destination root and per-entry writers. Files are written straight to their final
//! names (no temp or `.part` file); a writer that is dropped unfinished removes its file.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use zs_core::{Error, Result};

use crate::path::RelPath;

#[derive(Clone, Debug)]
pub struct SinkOptions {
    /// Reject a second entry whose name differs only by case (and exact duplicates).
    pub detect_case_collisions: bool,
}

impl Default for SinkOptions {
    fn default() -> Self {
        Self {
            detect_case_collisions: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    /// Fails if the file already exists.
    CreateNew,
    /// Used only by resume: reuse and truncate an existing regular file.
    Truncate,
}

pub struct DestRoot {
    root: PathBuf,
    seen: Mutex<HashSet<String>>,
    opts: SinkOptions,
}

impl DestRoot {
    /// Creates the root if needed and canonicalises it once.
    pub fn new(root: &Path, opts: SinkOptions) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        Ok(Self {
            root: root.canonicalize()?,
            seen: Mutex::new(HashSet::new()),
            opts,
        })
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

    pub fn create_dir(&self, rel: &RelPath, mode: Option<u32>) -> Result<()> {
        let path = self.checked_path(rel)?;
        std::fs::create_dir_all(&path)?;
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            // Keep owner rwx so later entries can still be written into the directory.
            let perms = std::fs::Permissions::from_mode((m & 0o777) | 0o700);
            std::fs::set_permissions(&path, perms)?;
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
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut oo = OpenOptions::new();
        oo.write(true);
        match mode {
            OpenMode::CreateNew => {
                oo.create_new(true);
            }
            OpenMode::Truncate => {
                if let Ok(m) = std::fs::symlink_metadata(&path) {
                    if !m.file_type().is_file() {
                        return Err(Error::UnsafePath(format!(
                            "{} exists and is not a regular file",
                            rel.to_unix_string()
                        )));
                    }
                }
                oo.create(true).truncate(true);
            }
        }
        let file = oo.open(&path)?;
        Ok(EntryWriter {
            file: Some(file),
            path,
            name: rel.to_unix_string(),
            written: 0,
            hasher: crc32fast::Hasher::new(),
            expected,
            finished: false,
        })
    }
}

pub struct EntryWriter {
    file: Option<File>,
    path: PathBuf,
    name: String,
    written: u64,
    hasher: crc32fast::Hasher,
    expected: Option<u64>,
    finished: bool,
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
                return Err(Error::Corrupt(format!(
                    "{}: expected {exp} bytes, got {}",
                    self.name, self.written
                )));
            }
        }
        if let Some(want) = expected_crc {
            if self.hasher.clone().finalize() != want {
                return Err(Error::CrcMismatch {
                    path: self.name.clone(),
                });
            }
        }
        if let Some(mut f) = self.file.take() {
            f.flush()?;
        }
        if let Some(t) = mtime {
            filetime::set_file_mtime(&self.path, filetime::FileTime::from_system_time(t))?;
        }
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            // setuid, setgid and sticky bits are never applied.
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(m & 0o777))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        self.finished = true;
        Ok(self.written)
    }
}

impl Drop for EntryWriter {
    fn drop(&mut self) {
        if !self.finished {
            drop(self.file.take());
            let _ = std::fs::remove_file(&self.path);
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
}
