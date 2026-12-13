#![cfg(feature = "rar")]
//! RAR through libarchive: fixtures from `tests/fixtures` (provenance in its README).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, ProgressEvent, ProgressSink, Result};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};
use zs_sink::{DestRoot, LimitTracker, SinkOptions};
use zs_stream::extract_rar;
use zs_stream::meter::Meter;
use zs_stream::rar::{extract_rar_blocking, RarCtx, RarReport};
use zs_testkit::fixtures::pseudo_random;
use zs_testkit::rar::{rar5_stored, RarItem};
use zs_testkit::{Behavior, TestServer};
use zs_zip::{ExtractOptions, ExtractReport};

#[derive(Default)]
struct Collect(Mutex<Vec<String>>);
impl ProgressSink for Collect {
    fn on_event(&self, ev: ProgressEvent) {
        if let ProgressEvent::Warning(w) = ev {
            self.0.lock().unwrap().push(w);
        }
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    std::fs::read(p.join(name)).unwrap()
}

fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, m: &mut BTreeMap<String, Option<Vec<u8>>>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if p.is_dir() {
                m.insert(format!("{rel}/"), None);
                walk(root, &p, m);
            } else {
                m.insert(rel, Some(std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(root, root, &mut m);
    m
}

struct Out {
    result: Result<RarReport>,
    dir: tempfile::TempDir,
    warnings: Vec<String>,
}

impl Out {
    fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        tree(&self.dir.path().join("out"))
    }
}

fn run_bytes(bytes: Vec<u8>, cfg: Config) -> Out {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let root = DestRoot::new(&dest, SinkOptions::default()).unwrap();
    let progress = Arc::new(Collect::default());
    let compressed = Arc::new(std::sync::atomic::AtomicU64::new(bytes.len() as u64));
    let mut meter = Meter::new(
        &cfg,
        compressed,
        CancellationToken::new(),
        dest.clone(),
        false,
    );
    let limits = LimitTracker::new(&cfg);
    let len = bytes.len() as u64;
    let mut ctx = RarCtx {
        root: &root,
        meter: &mut meter,
        limits: &limits,
        progress: progress.as_ref(),
        max_entries: cfg.max_entries,
        total_len: Some(len),
        mode: zs_sink::OpenMode::CreateNew,
        earlier: None,
    };
    let result = extract_rar_blocking(std::io::Cursor::new(bytes), &mut ctx);
    let warnings = progress.0.lock().unwrap().clone();
    Out {
        result,
        dir,
        warnings,
    }
}

fn files(t: &BTreeMap<String, Option<Vec<u8>>>) -> Vec<&str> {
    t.iter()
        .filter(|(_, v)| v.is_some())
        .map(|(k, _)| k.as_str())
        .collect()
}

fn crc(b: &[u8]) -> u32 {
    crc32fast::hash(b)
}

#[test]
fn rar4_stored_keeps_directories_files_and_unicode_names() {
    let o = run_bytes(fixture("rar4_stored.rar"), Config::default());
    let r = o.result.as_ref().unwrap();
    assert_eq!((r.files, r.dirs, r.skipped), (4, 6, 0));
    let t = o.tree();
    assert_eq!(t["sub/dir1/file1.txt"].as_deref(), Some(&b"file1\n"[..]));
    assert_eq!(t["sub/dir2/file2.txt"].as_deref(), Some(&b"file2\n"[..]));
    assert_eq!(
        t["sub/with space/long fn.txt"].as_deref(),
        Some(&b"long fn\n"[..])
    );
    let keys: Vec<_> = t.keys().collect();
    // macOS file systems list names back in decomposed form (NFD); both spellings are the
    // same name, so accept either.
    let nfc = "sub/üȵĩöḋè/file.txt";
    let nfd = "sub/u\u{308}ȵi\u{303}o\u{308}d\u{307}e\u{300}/file.txt";
    let uni = t
        .get(nfc)
        .or_else(|| t.get(nfd))
        .unwrap_or_else(|| panic!("unicode entry missing; extracted: {keys:?}"));
    assert_eq!(uni.as_deref(), Some(&b"file\n"[..]));
    assert!(t.contains_key("sub/empty/"));
}

#[test]
fn rar5_compressed_and_solid_archives_decode_correctly() {
    // Both fixtures hold two 2048-byte files whose CRC32 is 0xc5b7e6a2.
    for f in ["rar5_compressed.rar", "rar5_solid.rar"] {
        let o = run_bytes(fixture(f), Config::default());
        let r = o.result.as_ref().unwrap();
        assert_eq!((r.files, r.bytes_written), (2, 4096), "{f}");
        let t = o.tree();
        for name in ["stest1.txt", "stest2.txt"] {
            let d = t[name].as_deref().unwrap();
            assert_eq!((d.len(), crc(d)), (2048, 0xc5b7_e6a2), "{f} {name}");
        }
    }
}

#[test]
fn rar5_tree_fixture_extracts() {
    let o = run_bytes(fixture("rar5_tree.rar"), Config::default());
    o.result.as_ref().unwrap();
    let t = o.tree();
    assert_eq!(
        t["tree/branch1/leaf"].as_deref(),
        Some(&b"Hello World\n"[..])
    );
    assert_eq!(
        t["tree/branch2/leaf"].as_deref(),
        Some(&b"Goodbye World\n"[..])
    );
}

#[test]
fn rar4_solid_is_extracted_or_refused_never_corrupt() {
    // The system libarchive decides: 3.7 reports solid RAR4 as unsupported, newer ones may not.
    let o = run_bytes(fixture("rar4_solid.rar"), Config::default());
    match o.result {
        Ok(r) => assert_eq!(r.files, 2),
        Err(e) => assert!(matches!(e, Error::Unsupported(_)), "{e:?}"),
    }
}

#[test]
fn symlinks_and_hard_links_are_skipped_with_a_warning() {
    let o = run_bytes(fixture("rar5_symlinks.rar"), Config::default());
    let r = o.result.as_ref().unwrap();
    assert_eq!((r.files, r.skipped), (1, 2));
    assert_eq!(files(&o.tree()), ["data.txt"]);
    assert!(o.warnings.iter().any(|w| w.contains("symlink data_link")));

    let o = run_bytes(fixture("rar5_hardlinks.rar"), Config::default());
    let r = o.result.as_ref().unwrap();
    assert_eq!((r.files, r.skipped), (1, 2));
    assert_eq!(files(&o.tree()), ["stest1.txt"], "no empty stand-in files");
    assert!(o
        .warnings
        .iter()
        .any(|w| w.contains("hard link stest2.txt")));
}

#[test]
fn a_symlink_followed_by_a_file_through_it_cannot_escape() {
    // `up -> ..` then `up/pwned.txt`: the link is skipped, so the file lands inside.
    let o = run_bytes(fixture("rar5_symlink_traversal.rar"), Config::default());
    o.result.as_ref().unwrap();
    let out = o.dir.path().join("out");
    assert!(out.join("up/pwned.txt").is_file());
    assert!(!o.dir.path().join("pwned.txt").exists());
    assert!(!std::fs::symlink_metadata(out.join("up"))
        .unwrap()
        .is_symlink());
}

#[test]
fn encrypted_and_multi_volume_archives_are_unsupported() {
    // libarchive cannot decrypt RAR; it only notices that a password is needed.
    let o = run_bytes(fixture("rar5_encrypted.rar"), Config::default());
    assert!(
        matches!(o.result, Err(Error::PasswordRequired)),
        "{:?}",
        o.result
    );
    assert!(o.tree().is_empty());

    let o = run_bytes(fixture("rar5_volume1.rar"), Config::default());
    assert!(
        matches!(o.result, Err(Error::Unsupported(ref m)) if m.contains("multi-volume")),
        "{:?}",
        o.result
    );
}

#[test]
fn truncated_archives_fail_without_panicking() {
    let full = fixture("rar5_compressed.rar");
    for cut in [0, 5, 10, 30, 60, 150, 400, 800, 1500, 2000] {
        let o = run_bytes(full[..cut].to_vec(), Config::default());
        assert!(o.result.is_err(), "cut at {cut} gave {:?}", o.result);
    }
    // A cut anywhere must at least not panic or hang.
    for cut in (0..full.len()).step_by(37) {
        let _ = run_bytes(full[..cut].to_vec(), Config::default());
    }
    // And the same for a stored archive cut in the middle of a file's data.
    let big = rar5_stored(&[RarItem::File("big.bin", &pseudo_random(7, 500_000))]);
    let o = run_bytes(big[..big.len() / 2].to_vec(), Config::default());
    assert!(matches!(o.result, Err(Error::Corrupt(_))), "{:?}", o.result);
    assert!(
        !o.dir.path().join("out/big.bin").exists(),
        "no partial file is left"
    );
}

#[test]
fn traversal_and_absolute_names_are_refused() {
    for bad in ["../evil.txt", "a/../../evil.txt", "/abs/evil.txt"] {
        let a = rar5_stored(&[
            RarItem::File("fine.txt", b"ok"),
            RarItem::File(bad, b"evil"),
        ]);
        let o = run_bytes(a, Config::default());
        assert!(
            matches!(o.result, Err(Error::UnsafePath(_))),
            "{bad}: {:?}",
            o.result
        );
        assert!(!o.dir.path().join("evil.txt").exists(), "{bad}");
        assert!(!Path::new("/abs/evil.txt").exists(), "{bad}");
    }
}

#[test]
fn size_and_entry_limits_apply() {
    let a = rar5_stored(&[RarItem::File("a.bin", &[7u8; 5000])]);
    let cfg = Config {
        max_entry_uncompressed: 1000,
        ..Config::default()
    };
    let o = run_bytes(a, cfg);
    assert!(
        matches!(o.result, Err(Error::LimitExceeded(_))),
        "{:?}",
        o.result
    );

    let items: Vec<_> = (0..10).map(|i| format!("f{i}")).collect();
    let a = rar5_stored(
        &items
            .iter()
            .map(|n| RarItem::File(n, b"x"))
            .collect::<Vec<_>>(),
    );
    let cfg = Config {
        max_entries: 5,
        ..Config::default()
    };
    let o = run_bytes(a, cfg);
    assert!(
        matches!(o.result, Err(Error::LimitExceeded(_))),
        "{:?}",
        o.result
    );
}

#[test]
fn an_existing_file_is_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("a.txt"), b"mine").unwrap();
    let cfg = Config::default();
    let root = DestRoot::new(&dest, SinkOptions::default()).unwrap();
    let mut meter = Meter::new(
        &cfg,
        Arc::new(std::sync::atomic::AtomicU64::new(100)),
        CancellationToken::new(),
        dest.clone(),
        false,
    );
    let limits = LimitTracker::new(&cfg);
    let progress = Collect::default();
    let a = rar5_stored(&[RarItem::File("a.txt", b"theirs")]);
    let mut ctx = RarCtx {
        root: &root,
        meter: &mut meter,
        limits: &limits,
        progress: &progress,
        max_entries: cfg.max_entries,
        total_len: Some(a.len() as u64),
        mode: zs_sink::OpenMode::CreateNew,
        earlier: None,
    };
    assert!(extract_rar_blocking(std::io::Cursor::new(a), &mut ctx).is_err());
    assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"mine");
}

// ---- over HTTP -----------------------------------------------------------------------

fn url_of(s: &TestServer, path: &str) -> reqwest::Url {
    reqwest::Url::parse(&s.url(path)).unwrap()
}

async fn probe(s: &TestServer, path: &str, cfg: &Config) -> ProbeOutcome {
    probe_with(
        &url_of(s, path),
        cfg,
        ClientOptions {
            force_http1: false,
            no_proxy: true,
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

async fn serve(path: &str, bytes: Vec<u8>, b: Behavior) -> TestServer {
    let s = TestServer::start().await;
    s.add_file(path, bytes, b);
    s
}

async fn over_http(
    s: &TestServer,
    path: &str,
    dest: &Path,
    cfg: Config,
) -> (Result<ExtractReport>, Vec<String>) {
    let progress = Arc::new(Collect::default());
    let out = probe(s, path, &cfg).await;
    let r = extract_rar(
        out,
        ExtractOptions {
            cfg,
            dest: dest.to_path_buf(),
            sink: SinkOptions::default(),
            progress: progress.clone(),
            cancel: CancellationToken::new(),
            journal: None,
            check_space: false,
            password: None,
        },
    )
    .await;
    let w = progress.0.lock().unwrap().clone();
    (r, w)
}

fn big_archive() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let a = pseudo_random(1, 1_800_000);
    let b = pseudo_random(2, 900_000);
    let rar = rar5_stored(&[
        RarItem::Dir("d"),
        RarItem::File("d/a.bin", &a),
        RarItem::File("b.bin", &b),
    ]);
    (rar, a, b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ranged_server_is_read_in_parallel_blocks_with_identical_output() {
    let (rar, a, b) = big_archive();
    let s = serve("/x.rar", rar, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let cfg = Config {
        connections: 4,
        block_size: 128 * 1024,
        window_bytes: 1024 * 1024,
        ..Config::default()
    };
    let (r, _) = over_http(&s, "/x.rar", &dest, cfg).await;
    let r = r.unwrap();
    assert_eq!((r.files, r.dirs), (2, 1));
    assert_eq!(std::fs::read(dest.join("d/a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dest.join("b.bin")).unwrap(), b);
    let starts: std::collections::HashSet<String> = s
        .requests_for("/x.rar")
        .into_iter()
        .filter_map(|r| r.range)
        .collect();
    assert!(starts.len() >= 8, "block requests: {}", starts.len());
    assert!(r.requests >= 8);
}

#[tokio::test]
async fn a_server_without_ranges_is_read_with_one_request() {
    let (rar, a, _) = big_archive();
    let beh = Behavior {
        ranges: false,
        ..Behavior::default()
    };
    let s = serve("/x.rar", rar, beh).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let (r, _) = over_http(&s, "/x.rar", &dest, Config::default()).await;
    r.unwrap();
    assert_eq!(std::fs::read(dest.join("d/a.bin")).unwrap(), a);
    assert_eq!(s.requests_for("/x.rar").len(), 1);
}

#[tokio::test]
async fn a_fixture_served_over_http_matches_the_local_extraction() {
    let s = serve(
        "/s.rar",
        fixture("rar5_compressed.rar"),
        Behavior::default(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let (r, _) = over_http(&s, "/s.rar", &dest, Config::default()).await;
    assert_eq!(r.unwrap().files, 2);
    let local = run_bytes(fixture("rar5_compressed.rar"), Config::default());
    assert_eq!(tree(&dest), local.tree());
}

#[tokio::test]
async fn a_truncated_download_is_an_error_not_a_partial_success() {
    let (rar, _, _) = big_archive();
    let cut = rar[..rar.len() - 400_000].to_vec();
    let s = serve("/x.rar", cut, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let (r, _) = over_http(&s, "/x.rar", &dest, Config::default()).await;
    assert!(r.is_err(), "{r:?}");
    assert!(!dest.join("b.bin").exists());
}

#[tokio::test]
async fn non_rar_containers_are_refused() {
    let s = serve(
        "/x.rar",
        b"PK\x03\x04 not a rar at all, long enough to sniff".to_vec(),
        Behavior::default(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let (r, _) = over_http(&s, "/x.rar", &tmp.path().join("out"), Config::default()).await;
    assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
}

// --- Continuing after an interrupted run -------------------------------------------------

use zs_core::SourceIdentity;
use zs_stream::earlier::{self, Earlier};
use zs_zip::JournalOptions;

fn opts_for(dest: &Path, jo: JournalOptions) -> ExtractOptions {
    ExtractOptions {
        cfg: Config::default(),
        dest: dest.to_path_buf(),
        sink: SinkOptions::default(),
        progress: Arc::new(Collect::default()),
        cancel: CancellationToken::new(),
        journal: Some(jo),
        check_space: false,
        password: None,
    }
}

/// One run over `bytes` (which may be cut short) of an archive that is `full_len` long.
fn run_journal(bytes: &[u8], full_len: u64, dest: &Path, jo: JournalOptions) -> Result<RarReport> {
    let opts = opts_for(dest, jo);
    let id = SourceIdentity {
        total_len: full_len,
        etag: Some("\"one\"".into()),
        last_modified: None,
        accepts_ranges: true,
    };
    let header = earlier::header("rar", &id, 0, 0);
    let mut earlier = Earlier::load(&opts, &header)?;
    earlier.start(&opts, &header)?;
    let owned = std::mem::take(&mut earlier.owned);
    let root = DestRoot::new(dest, SinkOptions::default())
        .unwrap()
        .tracking(earlier.journal.as_ref(), owned);
    let cfg = Config::default();
    let mut meter = Meter::new(
        &cfg,
        Arc::new(std::sync::atomic::AtomicU64::new(bytes.len() as u64)),
        CancellationToken::new(),
        dest.to_path_buf(),
        false,
    );
    let limits = LimitTracker::new(&cfg);
    let progress = Collect::default();
    let mut ctx = RarCtx {
        root: &root,
        meter: &mut meter,
        limits: &limits,
        progress: &progress,
        max_entries: cfg.max_entries,
        total_len: Some(bytes.len() as u64),
        mode: earlier.mode,
        earlier: Some(&earlier),
    };
    let r = extract_rar_blocking(std::io::Cursor::new(bytes.to_vec()), &mut ctx);
    match &r {
        Ok(_) => {
            drop(root);
            earlier.succeeded()?;
        }
        Err(_) => earlier.failed(),
    }
    r
}

fn resume_archive() -> (Vec<u8>, Vec<(&'static str, Vec<u8>)>) {
    let files = vec![
        ("a.bin", pseudo_random(1, 50_000)),
        ("b.bin", pseudo_random(2, 60_000)),
        ("d/c.bin", pseudo_random(3, 70_000)),
        ("e.bin", pseudo_random(4, 80_000)),
    ];
    let items = [
        RarItem::File("a.bin", &files[0].1),
        RarItem::File("b.bin", &files[1].1),
        RarItem::Dir("d"),
        RarItem::File("d/c.bin", &files[2].1),
        RarItem::File("e.bin", &files[3].1),
    ];
    (rar5_stored(&items), files)
}

#[test]
fn a_rar_run_that_stopped_halfway_keeps_its_finished_files_and_the_next_run_skips_them() {
    let (full, files) = resume_archive();
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("out");
    let cut = full.len() * 6 / 10;
    let first = run_journal(
        &full[..cut],
        full.len() as u64,
        &dest,
        JournalOptions::default(),
    );
    assert!(matches!(first, Err(Error::Corrupt(_))), "{first:?}");
    assert!(dest.join(".zipstream").is_dir(), "the journal is kept");
    assert!(dest.join("a.bin").is_file(), "a finished file is kept");
    assert!(
        !dest.join("e.bin").exists(),
        "the unfinished one is not left behind"
    );

    // Same-size garbage in a finished file: a run that skipped it leaves it alone.
    std::fs::write(dest.join("a.bin"), vec![b'X'; 50_000]).unwrap();
    let second = run_journal(&full, full.len() as u64, &dest, JournalOptions::default()).unwrap();
    assert_eq!(second.files, 4);
    assert!(second.resumed_files >= 2, "{second:?}");
    assert_eq!(
        second.resumed_bytes + second.bytes_written,
        files.iter().map(|(_, d)| d.len() as u64).sum::<u64>()
    );
    assert_eq!(
        std::fs::read(dest.join("a.bin")).unwrap(),
        vec![b'X'; 50_000]
    );
    for (name, data) in files.iter().skip(1) {
        assert_eq!(&std::fs::read(dest.join(name)).unwrap(), data, "{name}");
    }
    assert!(
        !dest.join(".zipstream").exists(),
        "a clean finish removes the journal"
    );
}

#[test]
fn verify_rewrites_a_finished_file_that_changed_and_restart_rewrites_everything() {
    let (full, files) = resume_archive();
    for (restart, verify) in [(false, true), (true, false)] {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("out");
        let cut = full.len() * 6 / 10;
        let _ = run_journal(
            &full[..cut],
            full.len() as u64,
            &dest,
            JournalOptions::default(),
        );
        std::fs::write(dest.join("a.bin"), vec![b'X'; 50_000]).unwrap();
        let jo = JournalOptions {
            verify,
            restart,
            ..JournalOptions::default()
        };
        let r = run_journal(&full, full.len() as u64, &dest, jo).unwrap();
        assert_eq!(r.files, 4);
        assert_eq!(
            std::fs::read(dest.join("a.bin")).unwrap(),
            files[0].1,
            "restart={restart} verify={verify}"
        );
        if restart {
            assert_eq!(r.resumed_files, 0);
        } else {
            assert!(
                r.resumed_files >= 1,
                "the files that were fine are still skipped"
            );
        }
    }
}

#[test]
fn a_journal_from_a_different_archive_is_refused() {
    let (full, _) = resume_archive();
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("out");
    let cut = full.len() * 6 / 10;
    let _ = run_journal(
        &full[..cut],
        full.len() as u64,
        &dest,
        JournalOptions::default(),
    );
    let other = run_journal(
        &full,
        full.len() as u64 + 1,
        &dest,
        JournalOptions::default(),
    );
    assert!(matches!(other, Err(Error::RemoteChanged)), "{other:?}");
}
