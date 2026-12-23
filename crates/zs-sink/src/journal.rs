//! Resume journal: `<dest>/.zipstream/journal.jsonl`. A header line describing the remote
//! object and the plan, then two kinds of line:
//! - an entry line, appended only after `EntryWriter::finish` succeeded: "this file is
//!   complete";
//! - a `created` line, appended when the extraction creates a file: "this file is ours".
//!   A matching `removed` line follows if the unfinished file is deleted again. A resumed run
//!   may overwrite only files that are still ours.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zs_core::{Error, Result};

/// Directory (inside the destination) that holds the journal. Archives may not use this name.
pub const JOURNAL_DIR: &str = ".zipstream";
const FILE: &str = "journal.jsonl";
/// Appended to the name of a file that is written in several sittings.
pub const PARTIAL_SUFFIX: &str = ".zspart";
/// The compressed data of a zstd entry that is being kept so the entry can be continued.
pub const CACHE_SUFFIX: &str = ".zscache";
const FLUSH_EVERY: usize = 64;
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalHeader {
    pub v: u32,
    pub container: String,
    pub total_len: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub entries: u64,
    /// CRC32 over every entry's name, size and CRC.
    pub plan_crc: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub i: usize,
    pub name: String,
    pub size: u64,
    pub crc: u32,
}

/// A saved position inside a file that is still being written (under its `.zspart` name).
/// The latest one for an entry counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Entry index.
    pub part: usize,
    /// The entry's name in the archive.
    pub name: String,
    /// Where the file goes in the destination (differs from `name` when it was made safe).
    #[serde(default)]
    pub path: String,
    /// Where the entry's compressed data starts in the archive.
    pub data_start: u64,
    /// Compressed bytes decoded so far.
    pub consumed: u64,
    /// Output bytes on disk, and their CRC32.
    pub len: u64,
    pub crc: u32,
    /// Deflate only: bits of the last consumed byte that the next block starts with.
    pub bits: u8,
    pub bit_buf: u8,
    /// Zstd: what was saved is the entry's compressed data, kept in `<path>.zscache`:
    /// `consumed` bytes of it, whose CRC32 is `crc`. (The decoded file is made again from
    /// it, which takes no network.) `len` is how much had been decoded then.
    #[serde(default)]
    pub cache: bool,
    /// 7z: the position is in a folder's stream, not in one file, and this is the folder's
    /// unpacked offset it stands for. `consumed` is the matching offset in the packed stream,
    /// `len` and `crc` describe the file that was being written at that offset.
    #[serde(default)]
    pub at: u64,
}

#[derive(Serialize, Deserialize)]
struct Created {
    created: String,
}

#[derive(Serialize, Deserialize)]
struct Removed {
    removed: String,
}

/// An earlier run's journal: header, finished entries, and the names of the files it created.
pub type Loaded = (JournalHeader, Vec<JournalEntry>, HashSet<String>);

/// Fails with `RemoteChanged` unless `new` describes the same remote object and plan as `old`.
/// A strong ETag must match exactly; without one on both sides, size and Last-Modified must.
pub fn check_header(old: &JournalHeader, new: &JournalHeader) -> Result<()> {
    let same_object = match (&old.etag, &new.etag) {
        (Some(a), Some(b)) => a == b,
        (None, None) => old.total_len == new.total_len && old.last_modified == new.last_modified,
        _ => false,
    };
    if old.v != new.v
        || old.container != new.container
        || !same_object
        || old.total_len != new.total_len
        || old.entries != new.entries
        || old.plan_crc != new.plan_crc
    {
        return Err(Error::RemoteChanged);
    }
    Ok(())
}

struct State {
    file: File,
    unflushed: usize,
    last_flush: Instant,
    /// A write failed and its half line could not be cut off again: nothing may follow it.
    broken: bool,
}

pub struct Journal {
    dir: PathBuf,
    durable: bool,
    state: Mutex<State>,
}

fn io_err(msg: &str) -> Error {
    Error::Io(std::io::Error::other(msg.to_string()))
}

impl Journal {
    fn path_in(dir: &Path) -> PathBuf {
        dir.join(FILE)
    }

    /// Creates (replacing any old one) the journal in `dir` and writes the header.
    pub fn create(dir: &Path, header: &JournalHeader, durable: bool) -> Result<Journal> {
        std::fs::create_dir_all(dir)?;
        let mut file = File::create(Self::path_in(dir))?;
        let line = serde_json::to_string(header).map_err(|e| io_err(&e.to_string()))?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(Journal {
            dir: dir.to_path_buf(),
            durable,
            state: Mutex::new(State {
                file,
                unflushed: 0,
                last_flush: Instant::now(),
                broken: false,
            }),
        })
    }

    /// Reads an existing journal. `Ok(None)` when there is none or its header is unusable.
    /// A torn final line (no trailing newline, or not valid JSON) is ignored.
    pub fn load(dir: &Path) -> Result<Option<Loaded>> {
        let path = Self::path_in(dir);
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut lines = BufReader::new(file).split(b'\n').peekable();
        let Some(first) = lines.next() else {
            return Ok(None);
        };
        let Ok(header) = serde_json::from_slice::<JournalHeader>(&first?) else {
            return Ok(None);
        };
        let mut entries = Vec::new();
        let mut created = HashSet::new();
        while let Some(line) = lines.next() {
            let line = line?;
            // The last element may be a torn line; everything before it is complete.
            if let Ok(e) = serde_json::from_slice::<JournalEntry>(&line) {
                created.insert(e.name.clone());
                entries.push(e);
            } else if let Ok(c) = serde_json::from_slice::<Created>(&line) {
                created.insert(c.created);
            } else if let Ok(r) = serde_json::from_slice::<Removed>(&line) {
                created.remove(&r.removed);
            } else if serde_json::from_slice::<Checkpoint>(&line).is_ok() {
                // Read by `checkpoints`.
            } else if lines.peek().is_none() {
                break;
            } else {
                return Ok(None);
            }
        }
        Ok(Some((header, entries, created)))
    }

    /// The positions saved for files that were still unfinished, by entry index.
    pub fn checkpoints(dir: &Path) -> Result<HashMap<usize, Checkpoint>> {
        let mut found: HashMap<usize, Checkpoint> = HashMap::new();
        let file = match File::open(Self::path_in(dir)) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
            Err(e) => return Err(e.into()),
        };
        for line in BufReader::new(file).split(b'\n') {
            let line = line?;
            if let Ok(c) = serde_json::from_slice::<Checkpoint>(&line) {
                found.insert(c.part, c);
            } else if let Ok(e) = serde_json::from_slice::<JournalEntry>(&line) {
                found.remove(&e.i);
            } else if let Ok(r) = serde_json::from_slice::<Removed>(&line) {
                found.retain(|_, c| {
                    let base = if c.path.is_empty() { &c.name } else { &c.path };
                    let suffix = if c.cache {
                        CACHE_SUFFIX
                    } else {
                        PARTIAL_SUFFIX
                    };
                    format!("{base}{suffix}") != r.removed
                });
            }
        }
        Ok(found)
    }

    /// Saves a position. The file is written straight to the OS, so a restarted process sees
    /// it; a power cut is covered by the CRC check before continuing, or by `durable`.
    pub fn checkpoint(&self, c: &Checkpoint) -> Result<()> {
        self.write_line(c)
    }

    pub fn is_durable(&self) -> bool {
        self.durable
    }

    /// Opens an existing journal for appending, first cutting off a torn final line.
    pub fn open_append(dir: &Path, durable: bool) -> Result<Journal> {
        let path = Self::path_in(dir);
        let bytes = std::fs::read(&path)?;
        let keep = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
        if keep != bytes.len() {
            // Cut the torn tail. Truncating needs plain write access: on Windows a handle
            // opened append-only may not call SetEndOfFile (os error 5), so use a separate one.
            let cutter = OpenOptions::new().write(true).open(&path)?;
            cutter.set_len(keep as u64)?;
        }
        let file = OpenOptions::new().append(true).open(&path)?;
        Ok(Journal {
            dir: dir.to_path_buf(),
            durable,
            state: Mutex::new(State {
                file,
                unflushed: 0,
                last_flush: Instant::now(),
                broken: false,
            }),
        })
    }

    /// Records a finished entry. Call only after the file was completely written and checked.
    pub fn append(&self, e: &JournalEntry) -> Result<()> {
        self.write_line(e)
    }

    /// Records that this extraction created the file `name` (relative, `/`-separated).
    pub fn created(&self, name: &str) -> Result<()> {
        self.write_line(&Created {
            created: name.to_string(),
        })
    }

    /// Records that the unfinished file `name` was deleted: it is no longer ours.
    pub fn removed(&self, name: &str) -> Result<()> {
        self.write_line(&Removed {
            removed: name.to_string(),
        })
    }

    fn write_line<T: Serialize>(&self, value: &T) -> Result<()> {
        let mut line = serde_json::to_string(value).map_err(|e| io_err(&e.to_string()))?;
        line.push('\n');
        let mut st = self
            .state
            .lock()
            .map_err(|_| io_err("journal lock poisoned"))?;
        if st.broken {
            return Err(io_err(
                "the journal has a half-written line (the disk was full?)",
            ));
        }
        let before = st.file.metadata().map(|m| m.len());
        if let Err(e) = st.file.write_all(line.as_bytes()) {
            // A half line must not be followed by another one: they would run together into a
            // line in the middle that nothing can read, and the next run could not continue.
            // Cut it off again (a separate handle: see `open_append`); if that cannot be done,
            // refuse every later write, which leaves a torn last line, and that is tolerated.
            let cut = before.ok().and_then(|len| {
                let cutter = OpenOptions::new()
                    .write(true)
                    .open(Self::path_in(&self.dir))
                    .ok()?;
                cutter.set_len(len).ok()?;
                // A journal made by `create` is not opened for appending, so its write
                // position is still after the half line: put it back, or the next line would
                // leave a hole of zero bytes.
                st.file.seek(SeekFrom::Start(len)).ok()
            });
            if cut.is_none() {
                st.broken = true;
            }
            return Err(e.into());
        }
        st.unflushed += 1;
        if self.durable {
            st.file.sync_all()?;
            st.unflushed = 0;
            st.last_flush = Instant::now();
        } else if st.unflushed >= FLUSH_EVERY || st.last_flush.elapsed() >= FLUSH_INTERVAL {
            st.file.flush()?;
            st.unflushed = 0;
            st.last_flush = Instant::now();
        }
        Ok(())
    }

    /// Pushes buffered lines to the OS (call before returning an error to the user).
    pub fn flush(&self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .map_err(|_| io_err("journal lock poisoned"))?;
        st.file.flush()?;
        st.file.sync_data()?;
        st.unflushed = 0;
        st.last_flush = Instant::now();
        Ok(())
    }

    /// Extraction succeeded: delete the journal and its directory.
    pub fn finish(self) -> Result<()> {
        let dir = self.dir.clone();
        drop(self);
        match std::fs::remove_file(Self::path_in(&dir)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // Only removes the directory when nothing else lives there.
        let _ = std::fs::remove_dir(&dir);
        Ok(())
    }

    /// Deletes the journal file only (`--restart`); extracted files are never touched.
    pub fn discard(dir: &Path) -> Result<()> {
        match std::fs::remove_file(Self::path_in(dir)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr() -> JournalHeader {
        JournalHeader {
            v: 1,
            container: "zip".into(),
            total_len: 1000,
            etag: Some("\"abc\"".into()),
            last_modified: None,
            entries: 3,
            plan_crc: 77,
        }
    }

    fn ent(i: usize) -> JournalEntry {
        JournalEntry {
            i,
            name: format!("f{i}"),
            size: 10,
            crc: i as u32,
        }
    }

    #[test]
    fn append_then_reload() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(JOURNAL_DIR);
        let j = Journal::create(&dir, &hdr(), false).unwrap();
        for i in 0..5 {
            j.append(&ent(i)).unwrap();
        }
        j.flush().unwrap();
        let (h, e, _) = Journal::load(&dir).unwrap().unwrap();
        assert_eq!(h, hdr());
        assert_eq!(e, (0..5).map(ent).collect::<Vec<_>>());
    }

    #[test]
    fn missing_journal_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert!(Journal::load(d.path()).unwrap().is_none());
    }

    #[test]
    fn torn_last_line_is_ignored_and_cut_on_append() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(JOURNAL_DIR);
        let j = Journal::create(&dir, &hdr(), true).unwrap();
        j.append(&ent(0)).unwrap();
        j.append(&ent(1)).unwrap();
        drop(j);
        let p = dir.join(FILE);
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"i\":2,\"name\":\"f2\",\"si").unwrap(); // power cut mid-line
        drop(f);
        let (_, e, _) = Journal::load(&dir).unwrap().unwrap();
        assert_eq!(e.len(), 2);
        let j = Journal::open_append(&dir, true).unwrap();
        j.append(&ent(2)).unwrap();
        drop(j);
        let (_, e, _) = Journal::load(&dir).unwrap().unwrap();
        assert_eq!(e, (0..3).map(ent).collect::<Vec<_>>());
    }

    #[test]
    fn garbage_in_the_middle_or_header_is_unusable() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(JOURNAL_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(FILE), "not json\n").unwrap();
        assert!(Journal::load(&dir).unwrap().is_none());
        let h = serde_json::to_string(&hdr()).unwrap();
        let e = serde_json::to_string(&ent(0)).unwrap();
        std::fs::write(dir.join(FILE), format!("{h}\ngarbage\n{e}\n")).unwrap();
        assert!(Journal::load(&dir).unwrap().is_none());
    }

    #[test]
    fn header_checks() {
        let a = hdr();
        assert!(check_header(&a, &a).is_ok());
        let mut b = a.clone();
        b.etag = Some("\"other\"".into());
        assert!(matches!(check_header(&a, &b), Err(Error::RemoteChanged)));
        let mut b = a.clone();
        b.plan_crc = 78;
        assert!(matches!(check_header(&a, &b), Err(Error::RemoteChanged)));
        let mut b = a.clone();
        b.total_len = 1001;
        assert!(matches!(check_header(&a, &b), Err(Error::RemoteChanged)));
        // No etag on either side: size and last-modified decide.
        let mut x = a.clone();
        x.etag = None;
        x.last_modified = Some("Mon".into());
        assert!(check_header(&x, &x).is_ok());
        let mut y = x.clone();
        y.last_modified = Some("Tue".into());
        assert!(matches!(check_header(&x, &y), Err(Error::RemoteChanged)));
        // An etag appearing or disappearing counts as a change.
        assert!(matches!(check_header(&a, &x), Err(Error::RemoteChanged)));
    }

    #[test]
    fn finish_removes_file_and_dir_but_discard_keeps_dir() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(JOURNAL_DIR);
        let j = Journal::create(&dir, &hdr(), false).unwrap();
        j.finish().unwrap();
        assert!(!dir.exists());
        let j = Journal::create(&dir, &hdr(), false).unwrap();
        drop(j);
        Journal::discard(&dir).unwrap();
        assert!(Journal::load(&dir).unwrap().is_none());
        assert!(dir.exists());
        Journal::discard(&dir).unwrap(); // idempotent
    }

    /// A tmpfs of a few KiB, to run the disk out of room. Needs the right to mount, so the
    /// test is skipped where that is missing (as in ordinary CI runs as a normal user).
    #[cfg(target_os = "linux")]
    struct SmallDisk(std::path::PathBuf);

    #[cfg(target_os = "linux")]
    impl SmallDisk {
        fn new(at: &Path) -> Option<SmallDisk> {
            std::fs::create_dir_all(at).ok()?;
            let ok = std::process::Command::new("mount")
                .args(["-t", "tmpfs", "-o", "size=64k", "tmpfs"])
                .arg(at)
                .status()
                .ok()?
                .success();
            ok.then(|| SmallDisk(at.to_path_buf()))
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for SmallDisk {
        fn drop(&mut self) {
            let _ = std::process::Command::new("umount").arg(&self.0).status();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_does_not_leave_a_line_nothing_can_read() {
        let d = tempfile::tempdir().unwrap();
        let Some(disk) = SmallDisk::new(&d.path().join("small")) else {
            eprintln!("skipped: cannot mount a small disk here");
            return;
        };
        let filler = disk.0.join("filler");
        std::fs::write(&filler, vec![1u8; 44 * 1024]).unwrap();
        let dir = disk.0.join(JOURNAL_DIR);
        let j = Journal::create(&dir, &hdr(), false).unwrap();
        // Long lines, so that one write can be cut off halfway by the end of the disk.
        let long = "n".repeat(6000);
        let mut failed = false;
        for _ in 0..20 {
            if j.created(&long).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "the disk never filled up");
        // Room again (as when the failed file is deleted), and the next line must fit cleanly.
        std::fs::remove_file(&filler).unwrap();
        j.removed("some-file").unwrap();
        j.append(&ent(1)).unwrap();
        drop(j);
        let bytes = std::fs::read(Journal::path_in(&dir)).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        let (_, entries, _) = Journal::load(&dir)
            .unwrap()
            .expect("the journal is still readable");
        assert_eq!(entries.len(), 1);
    }
}
