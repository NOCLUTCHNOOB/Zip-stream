//! Mode B against a real HTTP test server.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, ProgressEvent, ProgressSink, Result};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};
use zs_sink::SinkOptions;
use zs_stream::source::{open_stream, Taps};
use zs_stream::{extract_stream, single_file_name};
use zs_testkit::fixtures::{
    compressible, gzip, gzip_zeros, pseudo_random, tar, tar_gz, tar_raw_name, tar_zst, zip_deflate,
    zip_stored, zip_streamed, zip_zstd, zstd_bytes, TarItem,
};
use zs_testkit::{Behavior, TestServer};
use zs_zip::{ExtractOptions, ExtractReport, JournalOptions};

#[derive(Default)]
struct Collect {
    warnings: Mutex<Vec<String>>,
    done: AtomicU64,
    cancel_after: Mutex<Option<(u64, CancellationToken)>>,
}

impl ProgressSink for Collect {
    fn on_event(&self, ev: ProgressEvent) {
        match ev {
            ProgressEvent::Warning(w) => self.warnings.lock().unwrap().push(w),
            ProgressEvent::EntryDone { .. } => {
                let n = self.done.fetch_add(1, Ordering::SeqCst) + 1;
                if let Some((limit, tok)) = &*self.cancel_after.lock().unwrap() {
                    if n >= *limit {
                        tok.cancel();
                    }
                }
            }
            _ => {}
        }
    }
}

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

fn opts(dest: &Path, cfg: Config, progress: Arc<dyn ProgressSink>) -> ExtractOptions {
    ExtractOptions {
        cfg,
        dest: dest.to_path_buf(),
        sink: SinkOptions::default(),
        progress,
        cancel: CancellationToken::new(),
        journal: None,
        check_space: false,
        password: None,
    }
}

async fn run(
    s: &TestServer,
    path: &str,
    dest: &Path,
    cfg: Config,
    name: &str,
) -> Result<ExtractReport> {
    let out = probe(s, path, &cfg).await;
    extract_stream(
        out,
        name.to_string(),
        opts(dest, cfg, Arc::new(Collect::default())),
    )
    .await
}

/// Files by relative path; directories as `name/` with no content.
fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            if e.file_type().unwrap().is_dir() {
                out.insert(format!("{name}/"), None);
                walk(&e.path(), &format!("{name}/"), out);
            } else {
                out.insert(name, Some(std::fs::read(e.path()).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

fn long_name() -> String {
    format!("long/{}.txt", "x".repeat(150))
}

fn sample_items(long: &str) -> Vec<TarItem<'_>> {
    vec![
        TarItem::Dir("top/"),
        TarItem::File("top/a.txt", compressible(1, 20_000)),
        TarItem::File("top/nested/deep/b.bin", pseudo_random(2, 5_000)),
        TarItem::File(long, compressible(3, 777)),
        TarItem::File("dír/ünï–文件.txt", b"unicode".to_vec()),
        TarItem::File("empty.txt", vec![]),
        TarItem::Symlink("top/link", "a.txt"),
    ]
}

fn expected_sample(long: &str) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut m = BTreeMap::new();
    for d in ["top/", "top/nested/", "top/nested/deep/", "long/", "dír/"] {
        m.insert(d.to_string(), None);
    }
    m.insert("top/a.txt".into(), Some(compressible(1, 20_000)));
    m.insert(
        "top/nested/deep/b.bin".into(),
        Some(pseudo_random(2, 5_000)),
    );
    m.insert(long.to_string(), Some(compressible(3, 777)));
    m.insert("dír/ünï–文件.txt".into(), Some(b"unicode".to_vec()));
    m.insert("empty.txt".into(), Some(vec![]));
    m
}

#[tokio::test]
async fn tar_gz_with_every_kind_of_entry() {
    let long = long_name();
    let s = serve(
        "/a.tar.gz",
        tar_gz(&sample_items(&long)),
        Behavior::default(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let progress = Arc::new(Collect::default());
    let out = probe(&s, "/a.tar.gz", &Config::default()).await;
    let r = extract_stream(
        out,
        "unused".into(),
        opts(&dest, Config::default(), progress.clone()),
    )
    .await
    .unwrap();
    assert_eq!(tree(&dest), expected_sample(&long));
    assert_eq!((r.files, r.skipped), (5, 1));
    let w = progress.warnings.lock().unwrap().clone();
    assert!(w.iter().any(|m| m.contains("symlink")), "{w:?}");
}

#[tokio::test]
async fn tar_zst_and_plain_tar_extract_the_same_tree() {
    let long = long_name();
    for (path, bytes) in [
        ("/a.tar.zst", tar_zst(&sample_items(&long))),
        ("/a.tar", tar(&sample_items(&long))),
    ] {
        let s = serve(path, bytes, Behavior::default()).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        run(&s, path, &dest, Config::default(), "x").await.unwrap();
        assert_eq!(tree(&dest), expected_sample(&long), "{path}");
    }
}

#[tokio::test]
async fn a_gz_file_is_named_after_the_url_and_two_members_concatenate() {
    let mut two = gzip(b"hello ");
    two.extend(gzip(b"world"));
    let s = serve("/dir/greeting.txt.gz", two, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let out = probe(&s, "/dir/greeting.txt.gz", &Config::default()).await;
    let name = single_file_name(
        &url_of(&s, "/dir/greeting.txt.gz"),
        zs_core::Container::Gzip,
    );
    assert_eq!(name, "greeting.txt");
    extract_stream(
        out,
        name,
        opts(&dest, Config::default(), Arc::new(Collect::default())),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(dest.join("greeting.txt")).unwrap(),
        b"hello world"
    );

    let s = serve(
        "/x.zst",
        zstd_bytes(&compressible(9, 100_000)),
        Behavior::default(),
    )
    .await;
    let dest2 = tmp.path().join("out2");
    run(&s, "/x.zst", &dest2, Config::default(), "x")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(dest2.join("x")).unwrap(),
        compressible(9, 100_000)
    );
}

#[tokio::test]
async fn a_server_without_ranges_is_read_with_exactly_one_request() {
    let long = long_name();
    let beh = Behavior {
        ranges: false,
        ..Behavior::default()
    };
    let s = serve("/a.tar.gz", tar_gz(&sample_items(&long)), beh).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = run(&s, "/a.tar.gz", &dest, Config::default(), "x")
        .await
        .unwrap();
    assert_eq!(tree(&dest), expected_sample(&long));
    assert_eq!(s.requests_for("/a.tar.gz").len(), 1);
    assert_eq!(r.requests, 0, "no range requests were made");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_blocks_give_identical_output_over_several_connections() {
    let items = [
        TarItem::File("big1.bin", pseudo_random(1, 2_000_000)),
        TarItem::File("big2.bin", pseudo_random(2, 1_500_000)),
        TarItem::File("small.txt", compressible(3, 1000)),
    ];
    let s = serve("/a.tar.gz", tar_gz(&items), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let cfg = Config {
        connections: 8,
        block_size: 256 * 1024,
        window_bytes: 2 * 1024 * 1024,
        ..Config::default()
    };
    run(&s, "/a.tar.gz", &dest, cfg, "x").await.unwrap();
    let t = tree(&dest);
    assert_eq!(
        t["big1.bin"].as_deref(),
        Some(&pseudo_random(1, 2_000_000)[..])
    );
    assert_eq!(
        t["big2.bin"].as_deref(),
        Some(&pseudo_random(2, 1_500_000)[..])
    );
    let starts: std::collections::HashSet<String> = s
        .requests_for("/a.tar.gz")
        .into_iter()
        .filter_map(|r| r.range)
        .filter_map(|r| {
            r.strip_prefix("bytes=")
                .map(|x| x.split('-').next().unwrap().to_string())
        })
        .collect();
    assert!(starts.len() > 1, "range starts: {starts:?}");
}

#[tokio::test]
async fn buffered_bytes_never_exceed_the_window() {
    let s = serve(
        "/a.tar.gz",
        tar_gz(&[TarItem::File("a.bin", pseudo_random(1, 6_000_000))]),
        Behavior::default(),
    )
    .await;
    let cfg = Config {
        connections: 4,
        block_size: 128 * 1024,
        window_bytes: 1024 * 1024,
        ..Config::default()
    };
    let out = probe(&s, "/a.tar.gz", &cfg).await;
    let taps = Taps {
        compressed: Arc::default(),
        err: Arc::default(),
        progress: None,
    };
    let opened = open_stream(out, &cfg, &CancellationToken::new(), taps).await;
    let stats = opened.stats.clone().unwrap();
    let mut reader = opened.reader;
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        std::io::copy(&mut reader, &mut std::io::sink()).unwrap();
        let _ = reader.read(&mut [0u8; 1]);
    })
    .await
    .unwrap();
    let peak = stats.get().peak_buffered_bytes;
    assert!(peak > 0 && peak <= cfg.window_bytes, "peak {peak}");
}

#[tokio::test]
async fn a_traversal_entry_is_refused_and_nothing_escapes_the_root() {
    let s = serve(
        "/e.tar",
        tar_raw_name(b"../escape.txt", b"bad"),
        Behavior::default(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = run(&s, "/e.tar", &dest, Config::default(), "x").await;
    assert!(matches!(r, Err(Error::UnsafePath(_))), "{r:?}");
    assert!(!tmp.path().join("escape.txt").exists());
    assert!(tree(&dest).is_empty());
    for bad in [&b"/abs.txt"[..], b"a/../../b"] {
        let s = serve("/e.tar", tar_raw_name(bad, b"x"), Behavior::default()).await;
        let d = tmp.path().join("o2");
        assert!(matches!(
            run(&s, "/e.tar", &d, Config::default(), "x").await,
            Err(Error::UnsafePath(_))
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_decompression_bomb_is_stopped_early() {
    let s = serve("/z.gz", gzip_zeros(64 << 20), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(0));
    let watcher = {
        let (stop, peak) = (stop.clone(), peak.clone());
        let file: PathBuf = dest.join("z");
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                if let Ok(m) = std::fs::metadata(&file) {
                    peak.fetch_max(m.len(), Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        })
    };
    let cfg = Config {
        max_ratio: 100,
        ..Config::default()
    };
    let r = run(&s, "/z.gz", &dest, cfg, "z").await;
    stop.store(true, Ordering::SeqCst);
    watcher.join().unwrap();
    assert!(matches!(r, Err(Error::LimitExceeded(_))), "{r:?}");
    assert!(
        peak.load(Ordering::SeqCst) <= 8 << 20,
        "wrote {}",
        peak.load(Ordering::SeqCst)
    );
    assert!(!dest.join("z").exists(), "the partial file is removed");
}

#[tokio::test]
async fn truncated_and_corrupt_archives_fail_cleanly() {
    let long = long_name();
    let files = [
        TarItem::File("a.bin", pseudo_random(1, 300_000)),
        TarItem::File(&long, pseudo_random(2, 300_000)),
    ];
    for (path, full) in [
        ("/a.tar.gz", tar_gz(&files)),
        ("/a.tar.zst", tar_zst(&files)),
    ] {
        for cut in [full.len() / 2, full.len() - 3, 100] {
            let s = serve(path, full[..cut].to_vec(), Behavior::default()).await;
            let tmp = tempfile::tempdir().unwrap();
            let r = run(&s, path, &tmp.path().join("o"), Config::default(), "x").await;
            assert!(
                matches!(r, Err(Error::Corrupt(_))),
                "{path} cut at {cut}: {r:?}"
            );
        }
    }
    // A flipped bit in the middle of a single gzip file: error, no partial file left.
    let mut g = gzip(&pseudo_random(5, 400_000));
    let mid = g.len() / 2;
    g[mid] ^= 0x10;
    let s = serve("/f.gz", g, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = run(&s, "/f.gz", &dest, Config::default(), "f").await;
    assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
    assert!(!dest.join("f").exists());
}

#[tokio::test]
async fn a_cancelled_run_resumes_and_skips_finished_entries() {
    let items: Vec<(String, Vec<u8>)> = (0..12)
        .map(|i| (format!("f{i:02}.bin"), pseudo_random(i as u64 + 1, 100_000)))
        .collect();
    let refs: Vec<TarItem<'_>> = items
        .iter()
        .map(|(n, d)| TarItem::File(n.as_str(), d.clone()))
        .collect();
    let s = serve("/a.tar.gz", tar_gz(&refs), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");

    // First run: cancel once 5 entries are done.
    let cfg = Config::default();
    let progress = Arc::new(Collect::default());
    let mut o = opts(&dest, cfg.clone(), progress.clone());
    *progress.cancel_after.lock().unwrap() = Some((5, o.cancel.clone()));
    o.journal = Some(JournalOptions::default());
    let r = extract_stream(probe(&s, "/a.tar.gz", &cfg).await, "x".into(), o).await;
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    let (_, entries, _) = zs_sink::Journal::load(&dest.join(".zipstream"))
        .unwrap()
        .unwrap();
    assert!(
        entries.len() >= 5 && entries.len() < 12,
        "{}",
        entries.len()
    );

    // Second run finishes; the finished entries are decoded but not rewritten.
    let mut o = opts(&dest, cfg.clone(), Arc::new(Collect::default()));
    o.journal = Some(JournalOptions::default());
    let r = extract_stream(probe(&s, "/a.tar.gz", &cfg).await, "x".into(), o)
        .await
        .unwrap();
    assert!(r.resumed_files >= 5, "{r:?}");
    assert_eq!(r.resumed_bytes, r.resumed_files * 100_000);
    assert_eq!(r.files, 12);
    let t = tree(&dest);
    for (n, d) in &items {
        assert_eq!(t[n].as_deref(), Some(&d[..]), "{n}");
    }
    assert!(!dest.join(".zipstream").exists());
}

#[tokio::test]
async fn existing_files_are_never_overwritten_without_a_journal() {
    let s = serve(
        "/a.tar",
        tar(&[TarItem::File("keep.txt", b"new".to_vec())]),
        Behavior::default(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("keep.txt"), b"mine").unwrap();
    assert!(run(&s, "/a.tar", &dest, Config::default(), "x")
        .await
        .is_err());
    assert_eq!(std::fs::read(dest.join("keep.txt")).unwrap(), b"mine");
}

#[tokio::test]
async fn non_stream_containers_are_refused() {
    let s = serve(
        "/a.zip",
        zip_deflate(&[("a", vec![1])]),
        Behavior::default(),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let r = run(&s, "/a.zip", &tmp.path().join("o"), Config::default(), "x").await;
    assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
}

fn no_ranges() -> Behavior {
    Behavior {
        ranges: false,
        ..Behavior::default()
    }
}

fn zip_files() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("d/", vec![]),
        ("d/a.txt", compressible(1, 50_000)),
        ("b.bin", pseudo_random(2, 9_000)),
        ("empty", vec![]),
    ]
}

fn zip_expected() -> BTreeMap<String, Option<Vec<u8>>> {
    let mut m = BTreeMap::new();
    m.insert("d/".to_string(), None);
    m.insert("d/a.txt".to_string(), Some(compressible(1, 50_000)));
    m.insert("b.bin".to_string(), Some(pseudo_random(2, 9_000)));
    m.insert("empty".to_string(), Some(vec![]));
    m
}

#[tokio::test]
async fn a_zip_on_a_server_without_ranges_extracts_from_one_stream() {
    for (label, zip) in [
        ("deflate", zip_deflate(&zip_files())),
        ("stored", zip_stored(&zip_files())),
        ("zstd", zip_zstd(&zip_files())),
    ] {
        let s = serve("/a.zip", zip, no_ranges()).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = run(&s, "/a.zip", &dest, Config::default(), "x").await;
        let r = r.unwrap_or_else(|e| panic!("{label}: {e:?}"));
        assert_eq!(tree(&dest), zip_expected(), "{label}");
        assert_eq!((r.files, r.dirs), (3, 1), "{label}");
        assert_eq!(s.requests_for("/a.zip").len(), 1);
    }
}

#[tokio::test]
async fn zips_with_data_descriptors_cannot_be_streamed() {
    // The zip crate's stream reader needs the sizes from the local header.
    for deflate in [false, true] {
        let s = serve("/a.zip", zip_streamed(&zip_files(), deflate), no_ranges()).await;
        let tmp = tempfile::tempdir().unwrap();
        let r = run(&s, "/a.zip", &tmp.path().join("o"), Config::default(), "x").await;
        assert!(
            matches!(r, Err(Error::Unsupported(_))),
            "deflate={deflate}: {r:?}"
        );
    }
}

#[tokio::test]
async fn a_streamed_zip_with_a_traversal_name_or_bad_data_is_refused() {
    let mut z = zip_stored(&[("xx/evil.txt", b"bad".to_vec())]);
    let from = b"xx/evil.txt";
    let to = b"../evil.txt";
    for i in 0..z.len() - from.len() {
        if &z[i..i + from.len()] == from {
            z[i..i + from.len()].copy_from_slice(to);
        }
    }
    let s = serve("/a.zip", z, no_ranges()).await;
    let tmp = tempfile::tempdir().unwrap();
    let r = run(&s, "/a.zip", &tmp.path().join("o"), Config::default(), "x").await;
    assert!(matches!(r, Err(Error::UnsafePath(_))), "{r:?}");

    let mut z = zip_deflate(&zip_files());
    let mid = 30 + 7 + 200;
    z[mid] ^= 0xFF;
    let s = serve("/b.zip", z, no_ranges()).await;
    let dest = tmp.path().join("o2");
    let r = run(&s, "/b.zip", &dest, Config::default(), "x").await;
    assert!(r.is_err(), "corruption must not pass");
}

/// Performance run: `cargo test --release -p zs-stream --test stream -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance run, needs about 1.5 GiB of RAM"]
async fn a_224_mib_tar_gz_over_loopback() {
    let files: Vec<(String, Vec<u8>)> = (0..28)
        .map(|i| (format!("f{i:02}.bin"), pseudo_random(i as u64 + 1, 8 << 20)))
        .collect();
    let items: Vec<TarItem<'_>> = files
        .iter()
        .map(|(n, d)| TarItem::File(n.as_str(), d.clone()))
        .collect();
    let archive = tar_gz(&items);
    let archive_len = archive.len();
    drop(items);
    let s = serve("/big.tar.gz", archive, Behavior::default()).await;
    for conns in [8usize, 1] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let cfg = Config {
            connections: conns,
            ..Config::default()
        };
        let t = std::time::Instant::now();
        let r = run(&s, "/big.tar.gz", &dest, cfg, "x").await.unwrap();
        let el = t.elapsed();
        println!(
            "connections={conns}: {el:?}, {:.0} MiB/s compressed, {} requests, archive {} MiB",
            archive_len as f64 / (1 << 20) as f64 / el.as_secs_f64(),
            r.requests,
            archive_len >> 20
        );
        assert_eq!(r.files, 28);
        let t = tree(&dest);
        assert_eq!(t["f13.bin"].as_deref(), Some(&files[13].1[..]));
    }
}

// ---- Part 11: xz and block-parallel decoding ----

fn multi_items() -> Vec<(String, Vec<u8>)> {
    vec![
        ("a.txt".to_string(), compressible(1, 400_000)),
        ("b.bin".to_string(), pseudo_random(2, 250_000)),
        ("sub/c.txt".to_string(), compressible(3, 300_000)),
    ]
}

fn as_items(v: &[(String, Vec<u8>)]) -> Vec<TarItem<'_>> {
    v.iter()
        .map(|(n, d)| TarItem::File(n.as_str(), d.clone()))
        .collect()
}

fn multi_expected() -> BTreeMap<String, Option<Vec<u8>>> {
    let mut m: BTreeMap<String, Option<Vec<u8>>> = multi_items()
        .into_iter()
        .map(|(n, d)| (n, Some(d)))
        .collect();
    m.insert("sub/".to_string(), None);
    m
}

async fn run_collect(
    s: &TestServer,
    path: &str,
    dest: &Path,
    cfg: Config,
) -> (Result<ExtractReport>, Vec<String>) {
    let progress = Arc::new(Collect::default());
    let out = probe(s, path, &cfg).await;
    let r = extract_stream(out, "x".into(), opts(dest, cfg, progress.clone())).await;
    let w = progress.warnings.lock().unwrap().clone();
    (r, w)
}

fn small_blocks() -> Config {
    Config {
        connections: 4,
        block_size: 128 * 1024,
        window_bytes: 1024 * 1024,
        decode_threads: 3,
        ..Config::default()
    }
}

async fn is_parallel(s: &TestServer, path: &str, cfg: &Config) -> bool {
    let out = probe(s, path, cfg).await;
    let taps = Taps {
        compressed: Arc::default(),
        err: Arc::default(),
        progress: None,
    };
    open_stream(out, cfg, &CancellationToken::new(), taps)
        .await
        .decoded
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_block_xz_extracts_and_warns_about_one_core() {
    use zs_testkit::fixtures::tar_xz;
    let items = multi_items();
    let s = serve("/a.tar.xz", tar_xz(&as_items(&items)), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let (r, warnings) = run_collect(&s, "/a.tar.xz", &dest, small_blocks()).await;
    r.unwrap();
    assert_eq!(tree(&dest), multi_expected());
    assert!(
        warnings.iter().any(|w| w.contains("single-block xz")),
        "{warnings:?}"
    );
    assert!(!is_parallel(&s, "/a.tar.xz", &small_blocks()).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiblock_xz_decodes_in_parallel_with_identical_output() {
    use zs_testkit::fixtures::{tar_xz, tar_xz_multiblock};
    let items = multi_items();
    let single = serve("/s.tar.xz", tar_xz(&as_items(&items)), Behavior::default()).await;
    let multi = serve(
        "/m.tar.xz",
        tar_xz_multiblock(&as_items(&items), 100_000),
        Behavior::default(),
    )
    .await;
    assert!(is_parallel(&multi, "/m.tar.xz", &small_blocks()).await);
    let tmp = tempfile::tempdir().unwrap();
    let (d1, d2) = (tmp.path().join("seq"), tmp.path().join("par"));
    let (r1, _) = run_collect(&single, "/s.tar.xz", &d1, small_blocks()).await;
    let (r2, w2) = run_collect(&multi, "/m.tar.xz", &d2, small_blocks()).await;
    r1.unwrap();
    r2.unwrap();
    assert!(w2.is_empty(), "no warning expected: {w2:?}");
    assert_eq!(tree(&d1), tree(&d2));
    assert_eq!(tree(&d2), multi_expected());
    // One decode thread gives the same bytes.
    let d3 = tmp.path().join("one");
    let cfg = Config {
        decode_threads: 1,
        ..small_blocks()
    };
    run_collect(&multi, "/m.tar.xz", &d3, cfg).await.0.unwrap();
    assert_eq!(tree(&d3), tree(&d2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seekable_zstd_is_parallel_and_plain_zstd_is_not() {
    use zs_testkit::fixtures::tar_zst_seekable;
    let items = multi_items();
    let s = serve(
        "/a.tar.zst",
        tar_zst_seekable(&as_items(&items), 128 * 1024),
        Behavior::default(),
    )
    .await;
    assert!(is_parallel(&s, "/a.tar.zst", &small_blocks()).await);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let (r, w) = run_collect(&s, "/a.tar.zst", &dest, small_blocks()).await;
    r.unwrap();
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(tree(&dest), multi_expected());

    let plain = serve(
        "/p.tar.zst",
        tar_zst(&as_items(&items)),
        Behavior::default(),
    )
    .await;
    assert!(!is_parallel(&plain, "/p.tar.zst", &small_blocks()).await);
    let d2 = tmp.path().join("plain");
    let (r, w) = run_collect(&plain, "/p.tar.zst", &d2, small_blocks()).await;
    r.unwrap();
    assert!(w.is_empty(), "plain zstd needs no warning: {w:?}");
    assert_eq!(tree(&d2), multi_expected());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_over_the_cap_falls_back_to_sequential() {
    use zs_testkit::fixtures::xz_multiblock;
    let cap = zs_stream::xz::MAX_BLOCK;
    let data = vec![0u8; (2 * cap + 2) as usize]; // two blocks of cap + 1 bytes
    let s = serve(
        "/big.xz",
        xz_multiblock(&data, cap + 1),
        Behavior::default(),
    )
    .await;
    assert!(!is_parallel(&s, "/big.xz", &Config::default()).await);
    let tmp = tempfile::tempdir().unwrap();
    let (r, w) = run_collect(&s, "/big.xz", &tmp.path().join("o"), Config::default()).await;
    // The single decoded file would be 128 MiB of zeros: the ratio limit stops it, which
    // also proves the sequential path ran. The warning names the cap.
    assert!(matches!(r, Err(Error::LimitExceeded(_))), "{r:?}");
    assert!(w.iter().any(|m| m.contains("64 MiB")), "{w:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_decoding_keeps_the_reader_window_and_fails_cleanly_on_damage() {
    use zs_testkit::fixtures::tar_xz_multiblock;
    let items = multi_items();
    let good = tar_xz_multiblock(&as_items(&items), 100_000);
    let s = serve("/m.tar.xz", good.clone(), Behavior::default()).await;
    let cfg = small_blocks();
    let out = probe(&s, "/m.tar.xz", &cfg).await;
    let taps = Taps {
        compressed: Arc::default(),
        err: Arc::default(),
        progress: None,
    };
    let opened = open_stream(out, &cfg, &CancellationToken::new(), taps).await;
    let stats = opened.stats.clone().unwrap();
    let mut reader = opened.reader;
    tokio::task::spawn_blocking(move || std::io::copy(&mut reader, &mut std::io::sink()).unwrap())
        .await
        .unwrap();
    let peak = stats.get().peak_buffered_bytes;
    assert!(peak > 0 && peak <= cfg.window_bytes, "peak {peak}");

    // A damaged block in the middle: an error, never a panic or silent success.
    let mut bad = good.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 0xFF;
    let s = serve("/bad.tar.xz", bad, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let (r, _) = run_collect(&s, "/bad.tar.xz", &tmp.path().join("o"), small_blocks()).await;
    assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");

    // A truncated file has no footer: sequential fallback, then a clean Corrupt error.
    let s = serve(
        "/cut.tar.xz",
        good[..good.len() / 2].to_vec(),
        Behavior::default(),
    )
    .await;
    let (r, w) = run_collect(&s, "/cut.tar.xz", &tmp.path().join("o2"), small_blocks()).await;
    assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
    assert!(w.iter().any(|m| m.contains("sequentially")), "{w:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_xz_file_is_named_from_the_url_and_works_without_ranges() {
    use zs_testkit::fixtures::{tar_xz, xz};
    let s = serve("/dir/log.txt.xz", xz(b"line one\nline two\n"), no_ranges()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let url = url_of(&s, "/dir/log.txt.xz");
    let name = single_file_name(&url, zs_core::Container::Xz);
    assert_eq!(name, "log.txt");
    let out = probe(&s, "/dir/log.txt.xz", &Config::default()).await;
    extract_stream(
        out,
        name,
        opts(&dest, Config::default(), Arc::new(Collect::default())),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(dest.join("log.txt")).unwrap(),
        b"line one\nline two\n"
    );

    let items = multi_items();
    let s = serve("/a.tar.xz", tar_xz(&as_items(&items)), no_ranges()).await;
    let d2 = tmp.path().join("tar");
    let (r, _) = run_collect(&s, "/a.tar.xz", &d2, Config::default()).await;
    r.unwrap();
    assert_eq!(tree(&d2), multi_expected());
    assert_eq!(s.requests_for("/a.tar.xz").len(), 1);
}

/// `cargo test --release -p zs-stream --test stream xz_threads -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "performance run"]
async fn xz_threads_1_vs_4() {
    use zs_testkit::fixtures::tar_xz_multiblock;
    let files: Vec<(String, Vec<u8>)> = (0..8)
        .map(|i| (format!("f{i}.txt"), compressible(i as u64 + 1, 8 << 20)))
        .collect();
    let items: Vec<TarItem<'_>> = files
        .iter()
        .map(|(n, d)| TarItem::File(n.as_str(), d.clone()))
        .collect();
    let archive = tar_xz_multiblock(&items, 4 << 20);
    println!("archive {} MiB", archive.len() >> 20);
    let s = serve("/b.tar.xz", archive, Behavior::default()).await;
    for threads in [1usize, 4] {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config {
            decode_threads: threads,
            ..Config::default()
        };
        let t = std::time::Instant::now();
        run(&s, "/b.tar.xz", &tmp.path().join("o"), cfg, "x")
            .await
            .unwrap();
        println!("threads={threads}: {:?}", t.elapsed());
    }
}
