#![cfg(feature = "rar")]
//! Password-protected RAR. Real archives made by the `rar` tool (see `tests/fixtures/README.md`)
//! cover interoperability; archives written by the `rars` crate cover size, structure and
//! resume (a writer and a reader from one library agree with each other, so those alone would
//! not prove compatibility).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use rars::{ArchiveVersion, Builder};
use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Error, Password, ProgressEvent, ProgressSink, RangeSource,
    Result, SourceIdentity,
};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};
use zs_sink::SinkOptions;
use zs_stream::rar::extract_rar_from;
use zs_stream::rar_crypt::{encrypted, extract_rar_encrypted};
use zs_testkit::fixtures::pseudo_random;
use zs_testkit::{Behavior, MemSource, TestServer};
use zs_zip::{ExtractOptions, ExtractReport, JournalOptions};

#[derive(Default)]
struct Events {
    warnings: Mutex<Vec<String>>,
    resumed: Mutex<u64>,
    done: Mutex<Vec<String>>,
}

impl ProgressSink for Events {
    fn on_event(&self, ev: ProgressEvent) {
        match ev {
            ProgressEvent::Warning(w) => self.warnings.lock().unwrap().push(w),
            ProgressEvent::Resumed { entries, .. } => *self.resumed.lock().unwrap() += entries,
            ProgressEvent::EntryDone { path, .. } => self.done.lock().unwrap().push(path),
            _ => {}
        }
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    std::fs::read(p.join(name)).unwrap()
}

fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, m: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".zipstream") {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, m);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                m.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(root, root, &mut m);
    m
}

fn opts(dest: &Path, password: Option<&str>, progress: Arc<Events>) -> ExtractOptions {
    ExtractOptions {
        cfg: Config::default(),
        dest: dest.to_path_buf(),
        sink: SinkOptions::default(),
        progress,
        cancel: CancellationToken::new(),
        journal: Some(JournalOptions::default()),
        check_space: false,
        password: password.map(Password::new),
    }
}

fn mem(bytes: Vec<u8>) -> Arc<dyn RangeSource> {
    Arc::new(MemSource::new(bytes))
}

struct Out {
    result: Result<ExtractReport>,
    dir: tempfile::TempDir,
}

impl Out {
    fn tree(&self) -> BTreeMap<String, Vec<u8>> {
        tree(&self.dir.path().join("out"))
    }
}

async fn run(bytes: Vec<u8>, password: Option<&str>) -> Out {
    run_source(mem(bytes), password).await
}

async fn run_source(source: Arc<dyn RangeSource>, password: Option<&str>) -> Out {
    let dir = tempfile::tempdir().unwrap();
    let events = Arc::new(Events::default());
    let o = opts(&dir.path().join("out"), password, events.clone());
    let result = extract_rar_encrypted(source, o).await;
    Out { result, dir }
}

fn lines(n: usize) -> Vec<u8> {
    (0..n)
        .flat_map(|i| format!("{i:03}\n").into_bytes())
        .collect()
}

// ---- real archives -------------------------------------------------------------------------

type Expected = Vec<(&'static str, Vec<u8>)>;

/// (fixture, files it must give). All use the password `password`.
fn real_archives() -> Vec<(&'static str, Expected)> {
    let rar5 = vec![("stest1.txt", lines(512)), ("stest2.txt", lines(512))];
    vec![
        ("rar5_encrypted.rar", rar5.clone()),
        ("rar5_encrypted_headers.rar", rar5.clone()),
        ("rar5_encrypted_blake2.rar", rar5),
        (
            "rar4_encrypted.rar",
            vec![("file1.txt", vec![]), ("file2.txt", vec![])],
        ),
        (
            "rar4_encrypted_headers.rar",
            vec![("file1.txt", vec![]), ("file2.txt", vec![])],
        ),
        (
            "rar2_encrypted.rar",
            vec![
                ("FILE1.TXT", b"file1\r\n".to_vec()),
                ("FILE2.TXT", b"file2\r\n".to_vec()),
            ],
        ),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_archives_extract_with_the_right_password() {
    for (name, want) in real_archives() {
        let o = run(fixture(name), Some("password")).await;
        let report = o.result.as_ref().unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(report.files, want.len() as u64, "{name}");
        let got = o.tree();
        assert_eq!(got.len(), want.len(), "{name}: {:?}", got.keys());
        for (file, bytes) in want {
            assert_eq!(got.get(file), Some(&bytes), "{name}: {file}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_password_is_refused_and_writes_nothing() {
    for (name, _) in real_archives() {
        let o = run(fixture(name), Some("not the password")).await;
        assert!(
            matches!(o.result, Err(Error::WrongPassword)),
            "{name}: {:?}",
            o.result
        );
        assert!(o.tree().is_empty(), "{name}: {:?}", o.tree().keys());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_password_asks_for_one() {
    for (name, _) in real_archives() {
        let o = run(fixture(name), None).await;
        assert!(
            matches!(o.result, Err(Error::PasswordRequired)),
            "{name}: {:?}",
            o.result
        );
        assert!(o.tree().is_empty(), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_bytes_tell_an_encrypted_archive_from_a_plain_one() {
    for (name, _) in real_archives() {
        assert!(encrypted(&*mem(fixture(name))).await, "{name}");
    }
    for plain in [
        "rar5_tree.rar",
        "rar5_compressed.rar",
        "rar4_stored.rar",
        "rar5_solid.rar",
    ] {
        assert!(!encrypted(&*mem(fixture(plain))).await, "{plain}");
    }
}

// ---- archives written for the tests --------------------------------------------------------

struct Spec {
    version: ArchiveVersion,
    solid: bool,
    store: bool,
    header: bool,
}

fn build(spec: &Spec, files: &[(&str, Vec<u8>)], dirs: &[&str], password: &str) -> Vec<u8> {
    let mut b = Builder::new(spec.version)
        .store(spec.store)
        .solid(spec.solid)
        .password(Some(password.as_bytes().to_vec()));
    if spec.header {
        b = b.header_encryption(true);
    }
    for d in dirs {
        b.add_directory(d.as_bytes().to_vec(), None, None).unwrap();
    }
    for (name, data) in files {
        b.add_bytes(name.as_bytes().to_vec(), data.clone(), None, None)
            .unwrap();
    }
    b.to_bytes().unwrap()
}

fn files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("one.bin", pseudo_random(1, 700_000)),
        ("dir/two.txt", lines(40_000)),
        ("dir/sub/empty.txt", vec![]),
        ("ünï/cödé.bin", pseudo_random(2, 90_000)),
        ("zeros.bin", vec![0u8; 3_000_000]),
        ("last.bin", pseudo_random(3, 1_500_000)),
    ]
}

fn expect(files: &[(&str, Vec<u8>)]) -> BTreeMap<String, Vec<u8>> {
    files
        .iter()
        .map(|(n, d)| ((*n).to_string(), d.clone()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn written_archives_of_every_kind_extract_byte_for_byte() {
    let f = files();
    let kinds = [
        (ArchiveVersion::Rar50, false, false, false),
        (ArchiveVersion::Rar50, true, false, false),
        (ArchiveVersion::Rar50, false, true, false),
        (ArchiveVersion::Rar50, false, false, true),
        (ArchiveVersion::Rar50, true, false, true),
        (ArchiveVersion::Rar29, false, false, false),
        (ArchiveVersion::Rar29, true, false, false),
        (ArchiveVersion::Rar29, false, false, true),
    ];
    for (version, solid, store, header) in kinds {
        let spec = Spec {
            version,
            solid,
            store,
            header,
        };
        let bytes = build(&spec, &f, &["dir", "dir/sub", "emptydir"], "pässwörd €");
        let o = run(bytes, Some("pässwörd €")).await;
        let name = format!("{version:?} solid={solid} store={store} header={header}");
        let report = o.result.as_ref().unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(report.files, f.len() as u64, "{name}");
        assert_eq!(o.tree(), expect(&f), "{name}");
        assert!(
            o.dir.path().join("out/emptydir").is_dir(),
            "{name}: empty directory"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_password_on_a_written_archive_writes_nothing() {
    let f = files();
    for (version, header) in [
        (ArchiveVersion::Rar50, false),
        (ArchiveVersion::Rar50, true),
        (ArchiveVersion::Rar29, false),
        (ArchiveVersion::Rar29, true),
    ] {
        let spec = Spec {
            version,
            solid: false,
            store: false,
            header,
        };
        let o = run(build(&spec, &f, &[], "right"), Some("wrong")).await;
        assert!(
            matches!(o.result, Err(Error::WrongPassword)),
            "{version:?} header={header}: {:?}",
            o.result
        );
        assert!(o.tree().is_empty(), "{version:?} header={header}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_big_archive_is_fetched_ahead_in_large_windows() {
    // About 12 MiB of incompressible data: several 1 MiB windows, with some fetched ahead.
    let f = vec![
        ("a.bin", pseudo_random(11, 5_000_000)),
        ("b.bin", pseudo_random(12, 4_000_000)),
        ("c.bin", pseudo_random(13, 3_000_000)),
    ];
    let spec = Spec {
        version: ArchiveVersion::Rar50,
        solid: false,
        store: true,
        header: false,
    };
    let bytes = build(&spec, &f, &[], "secret");
    let total = bytes.len() as u64;
    let o = run(bytes, Some("secret")).await;
    let report = o.result.as_ref().unwrap();
    assert_eq!(o.tree(), expect(&f));
    // The headers cost a few small requests and the data a few large ones; one request per
    // 4 KiB would mean the windows are not working.
    assert!(
        report.requests < total / (256 * 1024),
        "{} requests for {total} bytes",
        report.requests
    );
}

// ---- over HTTP and from a file -------------------------------------------------------------

fn url_of(s: &TestServer, path: &str) -> reqwest::Url {
    reqwest::Url::parse(&s.url(path)).unwrap()
}

async fn probe(s: &TestServer, path: &str) -> ProbeOutcome {
    probe_with(
        &url_of(s, path),
        &Config::default(),
        ClientOptions {
            force_http1: false,
            no_proxy: true,
        },
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

async fn over_http(
    bytes: Vec<u8>,
    behavior: Behavior,
    password: Option<&str>,
) -> (Result<ExtractReport>, tempfile::TempDir) {
    let s = TestServer::start().await;
    s.add_file("/x.rar", bytes, behavior);
    let outcome = probe(&s, "/x.rar").await;
    let dir = tempfile::tempdir().unwrap();
    let o = opts(
        &dir.path().join("out"),
        password,
        Arc::new(Events::default()),
    );
    let r = extract_rar_from(outcome, None, o).await;
    (r, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ranged_server_gives_the_same_files() {
    let f = files();
    let spec = Spec {
        version: ArchiveVersion::Rar50,
        solid: false,
        store: false,
        header: true,
    };
    let bytes = build(&spec, &f, &[], "secret");
    let (r, dir) = over_http(bytes.clone(), Behavior::default(), Some("secret")).await;
    r.unwrap();
    assert_eq!(tree(&dir.path().join("out")), expect(&f));

    let (r, dir) = over_http(bytes.clone(), Behavior::default(), None).await;
    assert!(matches!(r, Err(Error::PasswordRequired)), "{r:?}");
    assert!(tree(&dir.path().join("out")).is_empty());

    let (r, dir) = over_http(bytes, Behavior::default(), Some("nope")).await;
    assert!(matches!(r, Err(Error::WrongPassword)), "{r:?}");
    assert!(tree(&dir.path().join("out")).is_empty());
}

/// Folders come first and carry no encryption record, so the first bytes alone do not show
/// that the files after them are protected; the password must still be used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_that_starts_with_folders_is_still_known_to_be_protected() {
    let f = files();
    for version in [ArchiveVersion::Rar50, ArchiveVersion::Rar29] {
        let spec = Spec {
            version,
            solid: false,
            store: true,
            header: false,
        };
        let bytes = build(&spec, &f, &["dir", "dir/sub", "ünï", "emptydir"], "secret");
        let (r, dir) = over_http(bytes.clone(), Behavior::default(), Some("secret")).await;
        r.unwrap_or_else(|e| panic!("{version:?}: {e}"));
        assert_eq!(tree(&dir.path().join("out")), expect(&f), "{version:?}");

        let (r, dir) = over_http(bytes.clone(), Behavior::default(), None).await;
        assert!(
            matches!(r, Err(Error::PasswordRequired)),
            "{version:?} {r:?}"
        );
        assert!(tree(&dir.path().join("out")).is_empty(), "{version:?}");

        let (r, dir) = over_http(bytes, Behavior::default(), Some("nope")).await;
        assert!(matches!(r, Err(Error::WrongPassword)), "{version:?} {r:?}");
        assert!(tree(&dir.path().join("out")).is_empty(), "{version:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_ranges_says_to_download_first() {
    let b = Behavior {
        ranges: false,
        ..Behavior::default()
    };
    let (r, dir) = over_http(fixture("rar5_encrypted.rar"), b.clone(), Some("password")).await;
    match r {
        Err(Error::Unsupported(m)) => assert!(m.contains("range"), "{m}"),
        other => panic!("{other:?}"),
    }
    assert!(tree(&dir.path().join("out")).is_empty());
    // Without a password it still just asks for one.
    let (r, _) = over_http(fixture("rar5_encrypted.rar"), b, None).await;
    assert!(matches!(r, Err(Error::PasswordRequired)), "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_password_given_for_an_archive_that_is_not_encrypted_is_ignored() {
    let (r, dir) = over_http(
        fixture("rar5_tree.rar"),
        Behavior::default(),
        Some("unneeded"),
    )
    .await;
    r.unwrap();
    assert_eq!(
        tree(&dir.path().join("out")).get("tree/branch1/leaf"),
        Some(&b"Hello World\n".to_vec())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_file_uses_its_random_access_source() {
    // The engine hands over the file as a plain stream plus a source that can read any range.
    let bytes = fixture("rar5_encrypted_headers.rar");
    let outcome = ProbeOutcome::NoRange {
        container: zs_core::Container::Rar5,
        total_len: Some(bytes.len() as u64),
        first_chunk: Bytes::new(),
        rest: Box::pin(futures::stream::empty()) as ByteStream,
        name: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let o = opts(
        &dir.path().join("out"),
        Some("password"),
        Arc::new(Events::default()),
    );
    extract_rar_from(outcome, Some(mem(bytes)), o)
        .await
        .unwrap();
    assert_eq!(tree(&dir.path().join("out")).len(), 2);
}

// ---- resume and failure --------------------------------------------------------------------

/// A source whose large reads (the data windows; headers are read in pieces of at most 256 KiB) fail from
/// `limit` on, until the limit is cleared.
struct Cut {
    inner: MemSource,
    limit: Mutex<Option<u64>>,
}

impl Cut {
    fn new(bytes: Vec<u8>, limit: u64) -> Arc<Self> {
        Arc::new(Self {
            inner: MemSource::new(bytes),
            limit: Mutex::new(Some(limit)),
        })
    }
}

#[async_trait::async_trait]
impl RangeSource for Cut {
    fn identity(&self) -> &SourceIdentity {
        self.inner.identity()
    }
    async fn read_range(&self, range: ByteRange) -> Result<Bytes> {
        if let Some(limit) = *self.limit.lock().unwrap() {
            if range.start >= limit && range.len() > 256 * 1024 {
                return Err(Error::Network("connection lost".into()));
            }
        }
        self.inner.read_range(range).await
    }
    async fn read_suffix(&self, n: u64) -> Result<Bytes> {
        self.inner.read_suffix(n).await
    }
    async fn open_full_stream(&self) -> Result<ByteStream> {
        self.inner.open_full_stream().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_that_lost_its_connection_keeps_its_files_and_the_next_run_skips_them() {
    let f = vec![
        ("a.bin", pseudo_random(21, 3_000_000)),
        ("b.bin", pseudo_random(22, 3_000_000)),
        ("c.bin", pseudo_random(23, 3_000_000)),
    ];
    let spec = Spec {
        version: ArchiveVersion::Rar50,
        solid: false,
        store: true,
        header: false,
    };
    let bytes = build(&spec, &f, &[], "secret");
    let len = bytes.len() as u64;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");

    // Past the first file and a half, the data windows stop arriving.
    let cut = Cut::new(bytes.clone(), len / 2);
    let first = Arc::new(Events::default());
    let r = extract_rar_encrypted(cut.clone(), opts(&dest, Some("secret"), first)).await;
    let e = r.expect_err("the cut must stop the first run");
    assert!(matches!(e, Error::Network(_)), "{e:?}");
    let kept = tree(&dest);
    assert!(!kept.is_empty(), "a finished file should have been kept");
    for (name, data) in &kept {
        assert_eq!(expect(&f).get(name), Some(data), "{name} kept half-written");
    }

    // The same bytes, all reachable now.
    *cut.limit.lock().unwrap() = None;
    let second = Arc::new(Events::default());
    let report = extract_rar_encrypted(cut, opts(&dest, Some("secret"), second.clone()))
        .await
        .unwrap();
    assert_eq!(tree(&dest), expect(&f));
    assert_eq!(report.files, 3);
    assert_eq!(report.resumed_files, kept.len() as u64);
    assert_eq!(*second.resumed.lock().unwrap(), kept.len() as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_run_can_be_run_again_over_its_own_output() {
    let f = files();
    let spec = Spec {
        version: ArchiveVersion::Rar50,
        solid: true,
        store: false,
        header: false,
    };
    let bytes = build(&spec, &f, &[], "secret");
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let ev = Arc::new(Events::default());
    extract_rar_encrypted(mem(bytes.clone()), opts(&dest, Some("secret"), ev))
        .await
        .unwrap();
    // The journal is removed when a run succeeds, so this is a fresh run over existing files:
    // it must refuse to overwrite them rather than silently succeed or clobber them.
    let r = extract_rar_encrypted(
        mem(bytes),
        opts(&dest, Some("secret"), Arc::new(Events::default())),
    )
    .await;
    assert!(r.is_err(), "{r:?}");
    assert_eq!(tree(&dest), expect(&f));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn truncated_and_damaged_archives_fail_cleanly() {
    let f = files();
    let spec = Spec {
        version: ArchiveVersion::Rar50,
        solid: false,
        store: false,
        header: false,
    };
    let bytes = build(&spec, &f, &[], "secret");
    for cut in [8, 20, 60, bytes.len() / 3, bytes.len() - 5] {
        let o = run(bytes[..cut].to_vec(), Some("secret")).await;
        assert!(o.result.is_err(), "cut at {cut}");
    }
    // Flipped bytes inside the data of the first file: a checksum or decrypt failure, never a
    // panic and never a file that looks complete.
    let mut bad = bytes.clone();
    for i in (3000..4000).step_by(7) {
        bad[i] ^= 0x55;
    }
    let o = run(bad, Some("secret")).await;
    assert!(o.result.is_err());
    assert!(!o.tree().contains_key("one.bin"), "{:?}", o.tree().keys());
    // Not an archive at all.
    let o = run(vec![0x42; 5000], Some("secret")).await;
    assert!(o.result.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn size_limits_apply_before_anything_is_written() {
    let f = vec![("big.bin", pseudo_random(31, 400_000))];
    let spec = Spec {
        version: ArchiveVersion::Rar50,
        solid: false,
        store: true,
        header: false,
    };
    let bytes = build(&spec, &f, &[], "secret");
    let dir = tempfile::tempdir().unwrap();
    let mut o = opts(
        &dir.path().join("out"),
        Some("secret"),
        Arc::new(Events::default()),
    );
    o.cfg.max_entry_uncompressed = 100_000;
    let r = extract_rar_encrypted(mem(bytes), o).await;
    assert!(matches!(r, Err(Error::LimitExceeded(_))), "{r:?}");
    assert!(tree(&dir.path().join("out")).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_run_stops_with_cancelled() {
    let f = files();
    let spec = Spec {
        version: ArchiveVersion::Rar50,
        solid: false,
        store: true,
        header: false,
    };
    let bytes = build(&spec, &f, &[], "secret");
    let dir = tempfile::tempdir().unwrap();
    let o = opts(
        &dir.path().join("out"),
        Some("secret"),
        Arc::new(Events::default()),
    );
    o.cancel.cancel();
    let r = extract_rar_encrypted(mem(bytes), o).await;
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
}
