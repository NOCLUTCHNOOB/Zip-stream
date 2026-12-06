//! Security suite: hostile archives through the real binary. Every case checks that nothing
//! outside the destination changed (a snapshot of the parent directory before and after) and,
//! on Linux, that peak memory stayed within budget. Cases that must be refused also check the
//! exit code; cases that are merely skipped (links) check what was and was not created.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use zs_testkit::fixtures::{
    gzip_zeros, tar, tar_gz, tar_raw_name, tar_zst, zip_stored, zstd_bytes, TarItem,
};
use zs_testkit::sevenz::{lzma2, sevenz, Item};
use zs_testkit::{Behavior, TestServer};

/// Peak resident memory allowed for any case (the default window is far smaller).
const MEMORY_BUDGET_KIB: u64 = 768 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Exit code 1 and stderr containing the text.
    Refused(&'static str),
    /// Exit code 0.
    Succeeds,
}

struct Outcome {
    code: Option<i32>,
    stderr: String,
    peak_kib: Option<u64>,
}

fn bin() -> PathBuf {
    assert_cmd::cargo::cargo_bin("zipstream")
}

/// Runs the binary and, on Linux, polls `/proc/<pid>/status` for the high-water mark.
fn run_bin(args: &[String]) -> Outcome {
    let mut child = Command::new(bin())
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn zipstream");
    let pid = child.id();
    let mut peak = None;
    let status = loop {
        if let Some(s) = child.try_wait().expect("wait") {
            break s;
        }
        if let Ok(st) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
            if let Some(kib) = st
                .lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            {
                peak = Some(peak.map_or(kib, |p: u64| p.max(kib)));
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        use std::io::Read;
        let _ = e.read_to_string(&mut err);
    }
    Outcome {
        code: status.code(),
        stderr: err,
        peak_kib: peak,
    }
}

/// Everything under `root` except `skip`, with file contents, link targets and modes.
fn snapshot(root: &Path, skip: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, skip: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p == skip {
                continue;
            }
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            let md = std::fs::symlink_metadata(&p).unwrap();
            if md.file_type().is_symlink() {
                out.insert(rel, format!("link {:?}", std::fs::read_link(&p).unwrap()));
            } else if md.is_dir() {
                out.insert(rel.clone(), "dir".into());
                walk(root, &p, skip, out);
            } else {
                let data = std::fs::read(&p).unwrap();
                out.insert(
                    rel,
                    format!("file {} {}", data.len(), crc32fast::hash(&data)),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, skip, &mut out);
    out
}

struct Case {
    dir: tempfile::TempDir,
}

impl Case {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Sentinels next to the destination that an escape could clobber or extend.
        std::fs::write(dir.path().join("sentinel.txt"), b"untouched").unwrap();
        std::fs::create_dir(dir.path().join("outside")).unwrap();
        Self { dir }
    }
    fn dest(&self) -> PathBuf {
        self.dir.path().join("dest")
    }
}

async fn serve(bytes: Vec<u8>) -> TestServer {
    let s = TestServer::start().await;
    s.add_file("/f.bin", bytes, Behavior::default());
    s
}

/// Runs `bytes` through `zipstream extract` and checks the shared invariants. `before` may
/// prepare the case directory (for example plant a symlink).
async fn check(
    what: &str,
    bytes: Vec<u8>,
    expect: Expect,
    before: impl FnOnce(&Case),
) -> (Case, Outcome) {
    let case = Case::new();
    before(&case);
    let snap = snapshot(case.dir.path(), &case.dest());
    let s = serve(bytes).await;
    let args = vec![
        "extract".to_string(),
        "--no-proxy".into(),
        "--no-space-check".into(),
        s.url("/f.bin"),
        case.dest().display().to_string(),
    ];
    let o = tokio::task::spawn_blocking(move || run_bin(&args))
        .await
        .unwrap();
    assert_eq!(
        snapshot(case.dir.path(), &case.dest()),
        snap,
        "{what}: something outside the destination changed"
    );
    match expect {
        Expect::Refused(text) => {
            assert_eq!(o.code, Some(1), "{what}: {}", o.stderr);
            assert!(
                o.stderr.contains(text),
                "{what}: wanted {text:?} in {}",
                o.stderr
            );
        }
        Expect::Succeeds => assert_eq!(o.code, Some(0), "{what}: {}", o.stderr),
    }
    if let Some(p) = o.peak_kib {
        assert!(p < MEMORY_BUDGET_KIB, "{what}: peak {p} KiB over budget");
    }
    (case, o)
}

fn nothing_extracted(case: &Case) -> bool {
    // The resume journal directory may remain after a failed run; it holds no archive data.
    !case.dest().exists()
        || snapshot(&case.dest(), Path::new("/nonexistent"))
            .keys()
            .all(|k| k.starts_with(".zipstream"))
}

// ---- a tiny zip writer that can lie ------------------------------------------------------

struct RawEntry<'a> {
    cd_name: &'a [u8],
    local_name: &'a [u8],
    data: &'a [u8],
    cd_usize: u32,
    local_usize: u32,
    cd_extra: &'a [u8],
}

fn raw_zip(entries: &[RawEntry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for e in entries {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(e.data);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&e.local_usize.to_le_bytes());
        out.extend_from_slice(&(e.local_name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(e.local_name);
        out.extend_from_slice(e.data);
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&[0x1e, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&e.cd_usize.to_le_bytes());
        cd.extend_from_slice(&(e.cd_name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(e.cd_extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&[0; 4]);
        cd.extend_from_slice(&[0; 2]);
        cd.extend_from_slice(&(0o100_644u32 << 16).to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(e.cd_name);
        cd.extend_from_slice(e.cd_extra);
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

fn honest<'a>(name: &'a [u8], data: &'a [u8]) -> RawEntry<'a> {
    RawEntry {
        cd_name: name,
        local_name: name,
        data,
        cd_usize: data.len() as u32,
        local_usize: data.len() as u32,
        cd_extra: &[],
    }
}

/// A stored zip whose one entry has exactly this name.
fn zip_named(name: &[u8]) -> Vec<u8> {
    raw_zip(&[honest(name, b"evil")])
}

// ---- zip ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zip_names_that_escape_or_are_malformed_are_refused() {
    let long = vec![b'a'; 60_000];
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("zip-slip", zip_named(b"../evil.txt"), "unsafe path"),
        (
            "zip-slip deep",
            zip_named(b"a/../../evil.txt"),
            "unsafe path",
        ),
        (
            "absolute",
            zip_named(b"/tmp/zs-security-abs.txt"),
            "unsafe path",
        ),
        (
            "backslash escape",
            zip_named(b"..\\evil.txt"),
            "unsafe path",
        ),
        ("drive letter", zip_named(b"C:/evil.txt"), "unsafe path"),
        ("NUL in name", zip_named(b"a\0b.txt"), "unsafe path"),
        ("journal dir", zip_named(b".zipstream/x"), "unsafe path"),
    ];
    for (what, zip, text) in cases {
        let (case, _) = check(what, zip, Expect::Refused(text), |_| {}).await;
        assert!(nothing_extracted(&case), "{what}: left files behind");
    }
    assert!(!Path::new("/tmp/zs-security-abs.txt").exists());
    // A 60,000-byte name must fail cleanly (name too long), not panic or escape.
    let (_, o) = check(
        "long zip name",
        zip_named(&long),
        Expect::Refused(""),
        |_| {},
    )
    .await;
    assert!(!o.stderr.contains("panicked"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zip_size_and_header_lies_are_refused() {
    // Central directory claims 4 GiB for 5 bytes of stored data.
    let mut huge = honest(b"a.bin", b"12345");
    huge.cd_usize = 0xFFFF_FFF0;
    huge.local_usize = 0xFFFF_FFF0;
    let (case, _) = check(
        "cd 4 GiB, tiny data",
        raw_zip(&[huge]),
        Expect::Refused(""),
        |_| {},
    )
    .await;
    assert!(nothing_extracted(&case));

    // Central and local sizes disagree: the central directory is what the plan (and every
    // limit) is built from, and the data is checked against its CRC; nothing larger than the
    // central size is ever written.
    let mut lie = honest(b"a.bin", b"12345");
    lie.local_usize = 99;
    let (case, _) = check("size mismatch", raw_zip(&[lie]), Expect::Succeeds, |_| {}).await;
    assert_eq!(std::fs::read(case.dest().join("a.bin")).unwrap(), b"12345");

    // Local and central names disagree.
    let mismatch = RawEntry {
        cd_name: b"good.txt",
        local_name: b"evil.txt",
        ..honest(b"good.txt", b"hello")
    };
    let (case, _) = check(
        "name mismatch",
        raw_zip(&[mismatch]),
        Expect::Refused(""),
        |_| {},
    )
    .await;
    assert!(!case.dest().join("evil.txt").exists());

    // Zip64 extra field claiming 1 TiB for 5 bytes of data.
    let mut extra = vec![0x01, 0x00, 0x08, 0x00];
    extra.extend_from_slice(&(1u64 << 40).to_le_bytes());
    let z64 = RawEntry {
        cd_usize: 0xFFFF_FFFF,
        cd_extra: &extra,
        ..honest(b"a.bin", b"12345")
    };
    check(
        "zip64 size lie",
        raw_zip(&[z64]),
        Expect::Refused(""),
        |_| {},
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_entries_and_duplicates_are_refused() {
    // 20,000 central records pointing at one local entry: a zip bomb that reuses its data.
    let data = vec![b'z'; 100_000];
    let one = raw_zip(&[honest(b"n00000", &data)]);
    let cd_off = u32::from_le_bytes(one[one.len() - 6..one.len() - 2].try_into().unwrap()) as usize;
    let local = &one[..cd_off];
    let record = &one[cd_off..one.len() - 22];
    let n = 20_000usize;
    let mut z = local.to_vec();
    let mut cd = Vec::new();
    for i in 0..n {
        let mut r = record.to_vec();
        let name = format!("n{i:05}");
        r[46..52].copy_from_slice(name.as_bytes());
        cd.extend_from_slice(&r);
    }
    let cd_start = z.len() as u32;
    z.extend_from_slice(&cd);
    z.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    z.extend_from_slice(&[0, 0, 0, 0]);
    z.extend_from_slice(&(n as u16).to_le_bytes());
    z.extend_from_slice(&(n as u16).to_le_bytes());
    z.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    z.extend_from_slice(&cd_start.to_le_bytes());
    z.extend_from_slice(&[0, 0]);
    let (case, _) = check("overlapping entries", z, Expect::Refused(""), |_| {}).await;
    let written = snapshot(&case.dest(), Path::new("/nonexistent")).len();
    assert!(written < n, "all {n} overlapping entries were written");

    // The same name twice: the second is an error.
    let dup = raw_zip(&[honest(b"same.txt", b"one"), honest(b"same.txt", b"two")]);
    check("duplicate names", dup, Expect::Refused(""), |_| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_collisions_do_not_silently_overwrite() {
    let z = zip_stored(&[("File.txt", b"one".to_vec()), ("file.txt", b"two".to_vec())]);
    let (case, _) = check("case collision", z, Expect::Refused(""), |_| {}).await;
    // Whatever was written first must still hold its own data.
    if let Ok(d) = std::fs::read(case.dest().join("File.txt")) {
        assert_eq!(d, b"one");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pre_existing_symlink_in_the_destination_is_not_followed() {
    use std::os::unix::fs::symlink;
    let z = zip_stored(&[("link/evil.txt", b"evil".to_vec())]);
    let (case, _) = check("symlinked directory", z, Expect::Refused(""), |c| {
        std::fs::create_dir(c.dest()).unwrap();
        symlink(c.dir.path().join("outside"), c.dest().join("link")).unwrap();
    })
    .await;
    assert!(std::fs::read_dir(case.dir.path().join("outside"))
        .unwrap()
        .next()
        .is_none());

    // A symlink planted as the file itself.
    let z = zip_stored(&[("victim.txt", b"evil".to_vec())]);
    check("symlinked file", z, Expect::Refused(""), |c| {
        std::fs::create_dir(c.dest()).unwrap();
        symlink(
            c.dir.path().join("sentinel.txt"),
            c.dest().join("victim.txt"),
        )
        .unwrap();
    })
    .await;
    // `check` compared the snapshot: sentinel.txt is unchanged.
}

// ---- tar ---------------------------------------------------------------------------------

fn tar_with_link(name: &str, target: &str, kind: tar::EntryType) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_size(0);
    h.set_mode(0o777);
    b.append_link(&mut h, name, target).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_size(2);
    h.set_mode(0o644);
    b.append_data(&mut h, "after.txt", &b"ok"[..]).unwrap();
    b.into_inner().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tar_traversal_is_refused_and_links_are_skipped() {
    let (case, _) = check(
        "tar ../",
        tar_raw_name(b"../evil.txt", b"evil"),
        Expect::Refused("unsafe path"),
        |_| {},
    )
    .await;
    assert!(nothing_extracted(&case));
    check(
        "tar absolute",
        tar_raw_name(b"/tmp/zs-security-tar.txt", b"evil"),
        Expect::Refused("unsafe path"),
        |_| {},
    )
    .await;
    assert!(!Path::new("/tmp/zs-security-tar.txt").exists());

    for (what, name, target, kind) in [
        (
            "tar hard link to /etc/passwd",
            "pw",
            "/etc/passwd",
            tar::EntryType::Link,
        ),
        (
            "tar absolute symlink",
            "sl",
            "/etc/passwd",
            tar::EntryType::Symlink,
        ),
        (
            "tar relative escaping symlink",
            "up",
            "../../..",
            tar::EntryType::Symlink,
        ),
    ] {
        let (case, o) = check(
            what,
            tar_with_link(name, target, kind),
            Expect::Succeeds,
            |_| {},
        )
        .await;
        assert!(
            std::fs::symlink_metadata(case.dest().join(name)).is_err(),
            "{what}: the link was created"
        );
        assert_eq!(
            std::fs::read(case.dest().join("after.txt")).unwrap(),
            b"ok",
            "{what}"
        );
        let _ = o;
    }

    // A symlink followed by a file written through it.
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_size(0);
    b.append_link(&mut h, "esc", "..").unwrap();
    b.append(
        &{
            let mut h = tar::Header::new_gnu();
            h.as_old_mut().name[..11].copy_from_slice(b"esc/pwn.txt");
            h.set_size(3);
            h.set_mode(0o644);
            h.set_cksum();
            h
        },
        &b"bad"[..],
    )
    .unwrap();
    check(
        "symlink then file through it",
        b.into_inner().unwrap(),
        Expect::Succeeds,
        |_| {},
    )
    .await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn setuid_and_setgid_bits_are_stripped() {
    use std::os::unix::fs::PermissionsExt;
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(2);
    h.set_mode(0o6755);
    b.append_data(&mut h, "suid", &b"hi"[..]).unwrap();
    let (case, _) = check("setuid", b.into_inner().unwrap(), Expect::Succeeds, |_| {}).await;
    let mode = std::fs::metadata(case.dest().join("suid"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o6000, 0, "mode {mode:o}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tar_oddities_are_refused_or_survive() {
    // 100,000-character name (GNU long-name extension).
    let name = "d/".to_string() + &"n".repeat(100_000);
    let (_, o) = check(
        "100k name",
        tar(&[TarItem::File(&name, b"x".to_vec())]),
        Expect::Refused(""),
        |_| {},
    )
    .await;
    assert!(!o.stderr.contains("panicked"), "{}", o.stderr);

    // Duplicate names: the second is an error.
    check(
        "tar duplicate",
        tar(&[
            TarItem::File("same", b"one".to_vec()),
            TarItem::File("same", b"two".to_vec()),
        ]),
        Expect::Refused(""),
        |_| {},
    )
    .await;
}

// ---- bombs -------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compression_bombs_are_stopped_or_streamed_within_memory() {
    // zstd reaches ratios far over the limit (2000): refused long before 400 MB is written.
    let bomb = tar_zst(&[TarItem::File("zeros", vec![0u8; 400_000_000])]);
    assert!(bomb.len() < 100_000, "fixture is a real bomb");
    let (case, o) = check("zstd tar bomb", bomb, Expect::Refused("ratio"), |_| {}).await;
    let written: u64 = std::fs::metadata(case.dest().join("zeros"))
        .map(|m| m.len())
        .unwrap_or(0);
    assert!(
        written < 100_000_000,
        "{written} bytes written before the stop; {}",
        o.stderr
    );

    // A bare .zst of zeros.
    check(
        "zstd single bomb",
        zstd_bytes(&vec![0u8; 300_000_000]),
        Expect::Refused("ratio"),
        |_| {},
    )
    .await;

    // Deflate cannot exceed ~1032:1, which is under the limit, so this one is allowed;
    // the point is that it streams in bounded memory.
    let (case, _) = check(
        "gzip zeros",
        gzip_zeros(60_000_000),
        Expect::Succeeds,
        |_| {},
    )
    .await;
    let _ = case;
    let tgz = tar_gz(&[TarItem::File("z", vec![0u8; 20_000_000])]);
    check("tar.gz zeros", tgz, Expect::Succeeds, |_| {}).await;
}

// ---- 7z ----------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sevenz_traversal_names_are_refused() {
    for name in ["../evil.txt", "/abs-evil.txt", "a/../../evil.txt"] {
        let z = sevenz(&[Item::File(name, b"evil".to_vec())], 1, lzma2());
        let (case, _) = check(name, z, Expect::Refused("unsafe path"), |_| {}).await;
        assert!(nothing_extracted(&case), "{name}");
    }
}
