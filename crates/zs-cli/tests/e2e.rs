//! End-to-end tests: the real `zipstream` binary against the in-process test server.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use assert_cmd::Command;
use zs_testkit::fixtures::{compressible, pseudo_random, zip_deflate, zip_stored, zip_zstd};
use zs_testkit::{Behavior, TestServer};

const HOOK_ABORT: &str = "ZIPSTREAM_TEST_ABORT_AFTER_ENTRIES";
const HOOK_SPACE: &str = "ZIPSTREAM_FAKE_FREE_SPACE";

async fn serve(zip: Vec<u8>, b: Behavior) -> TestServer {
    let s = TestServer::start().await;
    s.add_file("/f.zip", zip, b);
    s
}

async fn zipstream(args: Vec<String>, env: Vec<(&'static str, String)>) -> Output {
    tokio::task::spawn_blocking(move || {
        let mut c = Command::cargo_bin("zipstream").unwrap();
        c.env_remove(HOOK_ABORT).env_remove(HOOK_SPACE).args(args);
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    })
    .await
    .unwrap()
}

fn extract_args(s: &TestServer, dest: &Path, extra: &[&str]) -> Vec<String> {
    let mut a: Vec<String> = ["extract", "--no-proxy", &s.url("/f.zip")]
        .iter()
        .map(|x| x.to_string())
        .collect();
    a.push(dest.display().to_string());
    a.extend(extra.iter().map(|x| x.to_string()));
    a
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &format!("{name}/"), out);
            } else {
                out.insert(name, std::fs::read(e.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

fn fifty() -> Vec<(String, Vec<u8>)> {
    (0..50)
        .map(|i| {
            (
                format!("dir{}/file{i:02}.txt", i % 5),
                compressible(i as u64 + 1, 2000 + i * 100),
            )
        })
        .collect()
}

fn as_refs(files: &[(String, Vec<u8>)]) -> Vec<(&str, Vec<u8>)> {
    files.iter().map(|(n, d)| (n.as_str(), d.clone())).collect()
}

fn expected(files: &[(String, Vec<u8>)]) -> BTreeMap<String, Vec<u8>> {
    files.iter().cloned().collect()
}

fn replace_all(b: &mut [u8], from: &[u8], to: &[u8]) {
    assert_eq!(from.len(), to.len());
    let mut i = 0;
    while i + from.len() <= b.len() {
        if &b[i..i + from.len()] == from {
            b[i..i + from.len()].copy_from_slice(to);
            i += from.len();
        } else {
            i += 1;
        }
    }
}

/// 50 files of 300 KB: big enough that an interrupted run leaves real work for the second.
fn big_fifty() -> (Vec<u8>, Vec<(String, Vec<u8>)>) {
    let files: Vec<(String, Vec<u8>)> = (0..50)
        .map(|i| (format!("f{i:02}.bin"), pseudo_random(i as u64 + 1, 300_000)))
        .collect();
    (zip_stored(&as_refs(&files)), files)
}

const SMALL_WINDOW: [&str; 6] = [
    "--connections",
    "2",
    "--block-size",
    "256KiB",
    "--window",
    "1MiB",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fifty_file_zip_extracts_to_an_identical_tree() {
    let files = fifty();
    let s = serve(zip_deflate(&as_refs(&files)), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let o = zipstream(extract_args(&s, &dest, &["--connections", "4"]), vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(tree(&dest), expected(&files));
    assert!(!dest.join(".zipstream").exists());
    assert!(String::from_utf8_lossy(&o.stdout).contains("extracted 50 files"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zstd_compressed_zip_extracts_over_ranges_and_from_one_stream() {
    // Method 93 (7-Zip, newer Info-ZIP): a real-world archive hit this as "unsupported".
    let files = fifty();
    for ranges in [true, false] {
        let b = Behavior {
            ranges,
            ..Behavior::default()
        };
        let s = serve(zip_zstd(&as_refs(&files)), b).await;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let o = zipstream(extract_args(&s, &dest, &["--connections", "4"]), vec![]).await;
        assert!(o.status.success(), "ranges={ranges}: {}", stderr(&o));
        assert_eq!(tree(&dest), expected(&files), "ranges={ranges}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_run_resumes_without_refetching_everything() {
    let (zip, files) = big_fifty();
    let zip_len = zip.len() as u64;
    let s = serve(zip, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");

    let o = zipstream(
        extract_args(&s, &dest, &SMALL_WINDOW),
        vec![(HOOK_ABORT, "5".into())],
    )
    .await;
    assert_eq!(o.status.code(), Some(130), "{}", stderr(&o));
    assert!(dest.join(".zipstream/journal.jsonl").exists());

    let o = zipstream(extract_args(&s, &dest, &SMALL_WINDOW), vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(tree(&dest), expected(&files));
    assert!(!dest.join(".zipstream").exists(), "journal removed");
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(!stdout.contains("0 resumed"), "{stdout}");
    let served = s.bytes_served();
    assert!(
        served * 2 < zip_len * 3,
        "served {served} bytes for a {zip_len} byte archive over both runs"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_etag_change_between_runs_is_refused() {
    let (zip, _) = big_fifty();
    let v1 = Behavior {
        etag: Some("\"v1\"".into()),
        ..Behavior::default()
    };
    let s = serve(zip.clone(), v1).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let o = zipstream(
        extract_args(&s, &dest, &SMALL_WINDOW),
        vec![(HOOK_ABORT, "5".into())],
    )
    .await;
    assert_eq!(o.status.code(), Some(130), "{}", stderr(&o));

    let v2 = Behavior {
        etag: Some("\"v2\"".into()),
        ..Behavior::default()
    };
    s.add_file("/f.zip", zip, v2);
    let o = zipstream(extract_args(&s, &dest, &SMALL_WINDOW), vec![]).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("remote file changed"), "{}", stderr(&o));

    // --restart accepts the new version and finishes.
    let mut args = extract_args(&s, &dest, &SMALL_WINDOW);
    args.push("--restart".into());
    let o = zipstream(args, vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn too_little_free_space_refuses_to_start_and_writes_nothing() {
    let files = fifty();
    let s = serve(zip_deflate(&as_refs(&files)), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let o = zipstream(
        extract_args(&s, &dest, &[]),
        vec![(HOOK_SPACE, "1000".into())],
    )
    .await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("need"), "{}", stderr(&o));
    assert!(!dest.exists(), "nothing may be written");

    let mut args = extract_args(&s, &dest, &["--no-space-check"]);
    args.push("--connections".into());
    args.push("2".into());
    let o = zipstream(args, vec![(HOOK_SPACE, "1000".into())]).await;
    assert!(o.status.success(), "{}", stderr(&o));
}

fn dir_total(root: &Path, names: &mut Vec<String>) -> u64 {
    let mut total = 0;
    let Ok(rd) = std::fs::read_dir(root) else {
        return 0;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Ok(m) = e.metadata() {
            if m.is_dir() {
                total += dir_total(&e.path(), names);
            } else {
                total += m.len();
                names.push(name);
            }
        }
    }
    total
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_times_disk_space_and_no_archive_or_temp_file_ever_appears() {
    let files: Vec<(String, Vec<u8>)> = (0..4)
        .map(|i| {
            (
                format!("part{i}.bin"),
                pseudo_random(i as u64 + 1, 16 << 20),
            )
        })
        .collect();
    let extracted: u64 = files.iter().map(|(_, d)| d.len() as u64).sum();
    let beh = Behavior {
        throttle_bps: Some(24 << 20),
        ..Behavior::default()
    };
    let s = serve(zip_stored(&as_refs(&files)), beh).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");

    let stop = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(0));
    let samples = Arc::new(AtomicU64::new(0));
    let bad: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let watcher = {
        let (stop, peak, samples, bad) = (stop.clone(), peak.clone(), samples.clone(), bad.clone());
        let parent: PathBuf = tmp.path().to_path_buf();
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let mut names = Vec::new();
                let total = dir_total(&parent, &mut names);
                peak.fetch_max(total, Ordering::SeqCst);
                samples.fetch_add(1, Ordering::SeqCst);
                for n in names {
                    let l = n.to_lowercase();
                    if l.ends_with(".zip") || l.ends_with(".part") || l.ends_with(".tmp") {
                        if let Ok(mut b) = bad.lock() {
                            b.push(n);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let o = zipstream(extract_args(&s, &dest, &["--connections", "4"]), vec![]).await;
    stop.store(true, Ordering::SeqCst);
    watcher.join().unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(tree(&dest).len(), 4);
    assert!(samples.load(Ordering::SeqCst) >= 5, "watcher barely ran");
    let peak = peak.load(Ordering::SeqCst);
    assert!(peak > 0, "watcher never saw any data");
    assert!(
        peak <= extracted + (1 << 20),
        "peak {peak} bytes for {extracted} extracted bytes"
    );
    let bad = bad.lock().unwrap();
    assert!(bad.is_empty(), "forbidden files seen: {bad:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_zip_slip_archive_fails_and_writes_nothing() {
    let mut z = zip_stored(&[
        ("ok.txt", b"fine".to_vec()),
        ("xx/evil.txt", b"bad".to_vec()),
    ]);
    replace_all(&mut z, b"xx/evil.txt", b"../evil.txt");
    let s = serve(z, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let o = zipstream(extract_args(&s, &dest, &[]), vec![]).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("unsafe path"), "{}", stderr(&o));
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_prints_container_size_and_totals() {
    let files = fifty();
    let zip = zip_deflate(&as_refs(&files));
    let zip_len = zip.len();
    let total: usize = files.iter().map(|(_, d)| d.len()).sum();
    let beh = Behavior {
        etag: Some("\"abc\"".into()),
        ..Behavior::default()
    };
    let s = serve(zip, beh).await;
    let url = format!("{}?token=SECRET", s.url("/f.zip"));
    let o = zipstream(vec!["probe".into(), "--no-proxy".into(), url], vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    for want in [
        "container: zip".to_string(),
        format!("size: {zip_len}"),
        "etag: \"abc\"".to_string(),
        "entries: 50".to_string(),
        format!("uncompressed: {total}"),
        "requests: ".to_string(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in:\n{out}");
    }
    assert!(!out.contains("SECRET"), "query string leaked:\n{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_have_clear_messages_and_exit_codes() {
    // A zip on a server without range support is read from one stream.
    let files = fifty();
    let s = serve(
        zip_deflate(&as_refs(&files)),
        Behavior {
            ranges: false,
            ..Behavior::default()
        },
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("o");
    let o = zipstream(extract_args(&s, &dest, &[]), vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(tree(&dest), expected(&files));
    assert_eq!(s.requests_for("/f.zip").len(), 1);

    // RAR in a build without the `rar` feature, and a container with no plan (bzip2).
    #[cfg(not(feature = "rar"))]
    let s = serve(
        vec![b'R', b'a', b'r', b'!', 0x1A, 0x07, 0x01, 0x00],
        Behavior::default(),
    )
    .await;
    #[cfg(not(feature = "rar"))]
    let o = zipstream(extract_args(&s, &tmp.path().join("x"), &[]), vec![]).await;
    #[cfg(not(feature = "rar"))]
    {
        assert_eq!(o.status.code(), Some(1));
        assert!(
            stderr(&o).contains("built without RAR support (rebuild with --features rar)"),
            "{}",
            stderr(&o)
        );
    }
    let s = serve(b"BZh91AY&SY".to_vec(), Behavior::default()).await;
    let o = zipstream(extract_args(&s, &tmp.path().join("y"), &[]), vec![]).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("not supported yet"), "{}", stderr(&o));

    // Usage error.
    let o = zipstream(vec!["extract".into()], vec![]).await;
    assert_eq!(o.status.code(), Some(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tar_gz_tar_zst_and_single_gz_extract_through_the_cli() {
    use zs_testkit::fixtures::{gzip, tar_gz, tar_zst, TarItem};
    let items = || {
        vec![
            TarItem::Dir("top/"),
            TarItem::File("top/a.txt", compressible(1, 30_000)),
            TarItem::File("b.bin", pseudo_random(2, 4_000)),
        ]
    };
    let want: BTreeMap<String, Vec<u8>> = [
        ("top/a.txt".to_string(), compressible(1, 30_000)),
        ("b.bin".to_string(), pseudo_random(2, 4_000)),
    ]
    .into();
    for (path, bytes) in [
        ("/f.tar.gz", tar_gz(&items())),
        ("/f.tar.zst", tar_zst(&items())),
    ] {
        let s = TestServer::start().await;
        s.add_file(path, bytes, Behavior::default());
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let args = vec![
            "extract".to_string(),
            "--no-proxy".into(),
            s.url(path),
            dest.display().to_string(),
        ];
        let o = zipstream(args, vec![]).await;
        assert!(o.status.success(), "{path}: {}", stderr(&o));
        assert_eq!(tree(&dest), want, "{path}");
        assert!(!dest.join(".zipstream").exists());
    }
    let s = TestServer::start().await;
    s.add_file("/notes.txt.gz", gzip(b"plain text"), Behavior::default());
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let args = vec![
        "extract".to_string(),
        "--no-proxy".into(),
        s.url("/notes.txt.gz"),
        dest.display().to_string(),
    ];
    let o = zipstream(args, vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        std::fs::read(dest.join("notes.txt")).unwrap(),
        b"plain text"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multiblock_tar_xz_extracts_through_the_cli_with_decode_threads() {
    use zs_testkit::fixtures::{tar_xz_multiblock, TarItem};
    let data: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
    let items = vec![TarItem::File("d/x.bin", data.clone())];
    let s = serve(tar_xz_multiblock(&items, 100_000), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let o = zipstream(extract_args(&s, &dest, &["--decode-threads", "2"]), vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(std::fs::read(dest.join("d/x.bin")).unwrap(), data);
}

fn get_args(s: &TestServer, path: &str, out: &Path, extra: &[&str]) -> Vec<String> {
    let mut a: Vec<String> = ["get", "--no-proxy", "--block-size", "64KiB", &s.url(path)]
        .iter()
        .map(|x| x.to_string())
        .collect();
    a.push(out.display().to_string());
    a.extend(extra.iter().map(|x| x.to_string()));
    a
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_downloads_resumes_and_checks_crc() {
    use zs_testkit::fixtures::pseudo_random;
    let data = pseudo_random(11, 1_000_000);
    let s = TestServer::start().await;
    s.add_file("/data.bin", data.clone(), Behavior::default());
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("data.bin");

    // Aborted after 4 blocks: unfinished, exit 130 or 1, sidecar present.
    let o = zipstream(
        get_args(&s, "/data.bin", &out, &["--connections", "2"]),
        vec![("ZIPSTREAM_TEST_ABORT_AFTER_BLOCKS", "4".into())],
    )
    .await;
    assert!(!o.status.success());
    assert!(tmp.path().join("data.bin.zsj").exists());

    // Resume with a CRC check.
    let crc = format!("{:08x}", crc32fast::hash(&data));
    let o = zipstream(get_args(&s, "/data.bin", &out, &["--crc32", &crc]), vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert!(!tmp.path().join("data.bin.zsj").exists());

    // Existing file is refused; a wrong CRC fails.
    let o = zipstream(get_args(&s, "/data.bin", &out, &[]), vec![]).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("--overwrite"), "{}", stderr(&o));
    let o = zipstream(
        get_args(&s, "/data.bin", &out, &["--overwrite", "--crc32", "1"]),
        vec![],
    )
    .await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("crc"), "{}", stderr(&o));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extract_on_a_plain_file_points_to_get() {
    let s = TestServer::start().await;
    s.add_file("/f.zip", vec![7u8; 5000], Behavior::default());
    let tmp = tempfile::tempdir().unwrap();
    let o = zipstream(extract_args(&s, &tmp.path().join("o"), &[]), vec![]).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("zipstream get"), "{}", stderr(&o));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sevenz_extracts_through_the_cli_and_needs_ranges() {
    use zs_testkit::sevenz::{lzma2, sevenz, Item};
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    let items = vec![
        Item::File("a/x.bin", data.clone()),
        Item::File("b.txt", b"hello".to_vec()),
        Item::Empty("e.txt"),
        Item::Dir("emptydir"),
    ];
    let archive = sevenz(&items, 1, lzma2());
    let s = serve(archive.clone(), Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let o = zipstream(extract_args(&s, &dest, &[]), vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(std::fs::read(dest.join("a/x.bin")).unwrap(), data);
    assert_eq!(std::fs::read(dest.join("b.txt")).unwrap(), b"hello");
    assert!(dest.join("emptydir").is_dir() && dest.join("e.txt").is_file());

    let s = serve(
        archive,
        Behavior {
            ranges: false,
            ..Behavior::default()
        },
    )
    .await;
    let o = zipstream(extract_args(&s, &tmp.path().join("n"), &[]), vec![]).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("range"), "{}", stderr(&o));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sevenz_continues_after_a_failed_run_through_the_cli() {
    use zs_testkit::sevenz::{copy, sevenz, Item};
    let files: Vec<(String, Vec<u8>)> = (0..10)
        .map(|i| (format!("d/f{i}.bin"), pseudo_random(50 + i as u64, 300_000)))
        .collect();
    let items: Vec<Item<'_>> = files
        .iter()
        .map(|(n, d)| Item::File(n, d.clone()))
        .collect();
    let good = sevenz(&items, 1, copy());
    // The last file's data is damaged in the first copy, so the first run stops there.
    let mut bad = good.clone();
    let at = 32 + 9 * 300_000 + 150_000;
    bad[at] ^= 0xff;
    let one = || Behavior {
        etag: Some("\"seven\"".into()),
        ..Behavior::default()
    };
    let s = serve(bad, one()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let o = zipstream(extract_args(&s, &dest, &SMALL_WINDOW), vec![]).await;
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(dest.join(".zipstream/journal.jsonl").exists());

    s.add_file("/f.zip", good, one());
    let o = zipstream(extract_args(&s, &dest, &SMALL_WINDOW), vec![]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!dest.join(".zipstream").exists(), "journal removed");
    for (n, d) in &files {
        assert_eq!(&std::fs::read(dest.join(n)).unwrap(), d, "{n}");
    }
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(
        stdout.contains("resumed") && !stdout.contains("0 resumed"),
        "{stdout}"
    );
}

#[cfg(feature = "rar")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rar_extracts_through_the_cli_and_refuses_unsafe_names() {
    use zs_testkit::rar::{rar5_stored, RarItem};
    let a = pseudo_random(4, 700_000);
    let rar = rar5_stored(&[
        RarItem::Dir("d"),
        RarItem::File("d/a.bin", &a),
        RarItem::File("hello.txt", b"hi\n"),
    ]);
    let s = serve(rar, Behavior::default()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("o");
    let o = zipstream(
        extract_args(&s, &dest, &["--block-size", "65536", "--window", "1048576"]),
        vec![],
    )
    .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let t = tree(&dest);
    assert_eq!(t["d/a.bin"], a);
    assert_eq!(t["hello.txt"], b"hi\n");
    assert!(
        s.requests_for("/f.zip").len() > 2,
        "{} requests",
        s.requests_for("/f.zip").len()
    );

    let bad = rar5_stored(&[RarItem::File("../escape.txt", b"x")]);
    let s = serve(bad, Behavior::default()).await;
    let dest = tmp.path().join("p");
    let o = zipstream(extract_args(&s, &dest, &[]), vec![]).await;
    assert_eq!(o.status.code(), Some(1));
    assert!(!tmp.path().join("escape.txt").exists());
}

/// Final table for BENCH.md: `--connections` 1, 4, 8 and auto against a per-connection
/// throttled server (2 MiB/s per connection, 16 MiB tar.gz).
/// `cargo test --release -p zs-cli --test e2e -- --ignored --nocapture connections_table`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn connections_table() {
    use zs_testkit::fixtures::{tar_gz, TarItem};
    let data = pseudo_random(9, 16 * 1024 * 1024);
    let archive = tar_gz(&[TarItem::File("big.bin", data.clone())]);
    let s = TestServer::start().await;
    s.add_file(
        "/f.zip",
        archive,
        Behavior {
            throttle_bps: Some(2 * 1024 * 1024),
            ..Behavior::default()
        },
    );
    println!("| connections | time | requests |\n|---|---|---|");
    for c in ["1", "4", "8", "auto"] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("o");
        let before = s.requests_for("/f.zip").len();
        let t = std::time::Instant::now();
        let o = zipstream(
            extract_args(
                &s,
                &dest,
                &[
                    "--connections",
                    c,
                    "--block-size",
                    "1MiB",
                    "--window",
                    "16MiB",
                ],
            ),
            vec![],
        )
        .await;
        let took = t.elapsed();
        assert!(o.status.success(), "{}", stderr(&o));
        assert_eq!(tree(&dest)["big.bin"], data);
        println!(
            "| {c} | {:.2} s | {} |",
            took.as_secs_f64(),
            s.requests_for("/f.zip").len() - before
        );
    }
}
