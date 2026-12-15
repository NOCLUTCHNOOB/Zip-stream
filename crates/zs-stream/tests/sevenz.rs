use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use sevenz_rust2::EncoderMethod;
use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, ProgressEvent, ProgressSink, RangeSource, Result};
use zs_sink::SinkOptions;
use zs_stream::extract_sevenz;
use zs_testkit::fixtures::{compressible, pseudo_random};
use zs_testkit::sevenz::{lzma2, method, sevenz, sevenz_encrypted, sevenz_encrypted_with, Item};
use zs_testkit::MemSource;
use zs_zip::{CountingSource, ExtractOptions, ExtractReport};

#[derive(Default)]
struct Collect(Mutex<Vec<String>>);
impl ProgressSink for Collect {
    fn on_event(&self, ev: ProgressEvent) {
        if let ProgressEvent::Warning(w) = ev {
            self.0.lock().unwrap().push(w);
        }
    }
}

fn small_cfg() -> Config {
    Config {
        connections: 4,
        block_size: 64 * 1024,
        window_bytes: 1024 * 1024,
        ..Config::default()
    }
}

struct Out {
    result: Result<ExtractReport>,
    dir: tempfile::TempDir,
    requests: u64,
    warnings: Vec<String>,
}

impl Out {
    fn dest(&self) -> std::path::PathBuf {
        self.dir.path().join("out")
    }
    fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        tree(&self.dest())
    }
}

fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut m = BTreeMap::new();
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
    walk(root, root, &mut m);
    m
}

async fn extract_with(bytes: Vec<u8>, cfg: Config) -> Out {
    let dir = tempfile::tempdir().unwrap();
    let counting = Arc::new(CountingSource::new(Arc::new(MemSource::new(bytes))));
    let progress = Arc::new(Collect::default());
    let opts = ExtractOptions {
        cfg,
        dest: dir.path().join("out"),
        sink: SinkOptions::default(),
        progress: progress.clone(),
        cancel: CancellationToken::new(),
        journal: None,
        check_space: false,
        password: None,
    };
    let src: Arc<dyn RangeSource> = counting.clone();
    let result = extract_sevenz(src, opts).await;
    let warnings = progress.0.lock().unwrap().clone();
    Out {
        result,
        dir,
        requests: counting.requests(),
        warnings,
    }
}

async fn extract(bytes: Vec<u8>) -> Out {
    extract_with(bytes, small_cfg()).await
}

fn files(n: usize) -> Vec<(String, Vec<u8>)> {
    (0..n)
        .map(|i| {
            let data = if i % 3 == 0 {
                pseudo_random(i as u64, 3_000 + i * 17)
            } else {
                compressible(i as u64, 20_000 + i * 31)
            };
            (format!("d{}/f{i}.bin", i % 4), data)
        })
        .collect()
}

fn items(v: &[(String, Vec<u8>)]) -> Vec<Item<'_>> {
    v.iter().map(|(n, d)| Item::File(n, d.clone())).collect()
}

fn expect(v: &[(String, Vec<u8>)]) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut m: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    for (n, d) in v {
        m.insert(n.clone(), Some(d.clone()));
        let mut parts: Vec<&str> = n.split('/').collect();
        parts.pop();
        let mut acc = String::new();
        for p in parts {
            acc.push_str(p);
            acc.push('/');
            m.insert(acc.clone(), None);
        }
    }
    m
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_solid_archive_uses_about_one_request_per_folder() {
    let f = files(40);
    let o = extract(sevenz(&items(&f), 1, lzma2())).await;
    let rep = o.result.as_ref().unwrap();
    assert_eq!(rep.files, 40);
    assert_eq!(o.tree(), expect(&f));
    assert!(o.requests <= 40 + 4, "{} requests", o.requests);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn solid_single_folder_and_multi_folder_archives() {
    let f = files(12);
    for per in [0usize, 4] {
        let o = extract(sevenz(&items(&f), per, lzma2())).await;
        o.result.as_ref().unwrap();
        assert_eq!(o.tree(), expect(&f), "per_folder {per}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_coder_round_trips() {
    let f = files(8);
    let coders = [
        ("copy", method(EncoderMethod::COPY)),
        ("lzma", method(EncoderMethod::LZMA)),
        ("lzma2", method(EncoderMethod::LZMA2)),
        ("deflate", method(EncoderMethod::DEFLATE)),
        ("bzip2", method(EncoderMethod::BZIP2)),
    ];
    for (name, m) in coders {
        for per in [1usize, 0] {
            let o = extract(sevenz(&items(&f), per, m.clone())).await;
            o.result
                .as_ref()
                .unwrap_or_else(|e| panic!("{name}/{per}: {e}"));
            assert_eq!(o.tree(), expect(&f), "{name} per_folder {per}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bcj_filter_on_an_executable() {
    // x86-looking code: many E8/E9 call and jump opcodes with 32-bit operands.
    let mut exe = Vec::new();
    for i in 0..20_000u32 {
        exe.extend_from_slice(&[0xE8]);
        exe.extend_from_slice(&(i.wrapping_mul(97)).to_le_bytes());
        exe.extend_from_slice(&[0x90, 0x55]);
    }
    let f = vec![("bin/app.exe".to_string(), exe)];
    let mut m = method(EncoderMethod::BCJ_X86_FILTER);
    m.extend(lzma2());
    let o = extract(sevenz(&items(&f), 0, m)).await;
    o.result.as_ref().unwrap();
    assert_eq!(o.tree(), expect(&f));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_files_empty_dirs_unicode_and_symlinks() {
    let data = compressible(5, 10_000);
    let it = vec![
        Item::Dir("empty_dir"),
        Item::Dir("nested/deeper"),
        Item::Empty("empty.txt"),
        Item::File("ünï/日本語.txt", data.clone()),
        Item::File("plain.txt", data.clone()),
        Item::Symlink("link", "plain.txt"),
    ];
    let o = extract(sevenz(&it, 0, lzma2())).await;
    o.result.as_ref().unwrap();
    let t = o.tree();
    assert_eq!(t.get("empty.txt"), Some(&Some(vec![])));
    assert_eq!(t.get("empty_dir/"), Some(&None));
    assert_eq!(t.get("nested/deeper/"), Some(&None));
    assert_eq!(t.get("ünï/日本語.txt"), Some(&Some(data.clone())));
    assert_eq!(t.get("plain.txt"), Some(&Some(data)));
    assert!(!t.contains_key("link"), "symlinks are skipped");
    assert!(
        o.warnings.iter().any(|w| w.contains("symlink")),
        "{:?}",
        o.warnings
    );
}

async fn extract_pw(bytes: Vec<u8>, password: Option<&str>) -> Out {
    let dir = tempfile::tempdir().unwrap();
    let counting = Arc::new(CountingSource::new(Arc::new(MemSource::new(bytes))));
    let progress = Arc::new(Collect::default());
    let opts = ExtractOptions {
        cfg: small_cfg(),
        dest: dir.path().join("out"),
        sink: SinkOptions::default(),
        progress: progress.clone(),
        cancel: CancellationToken::new(),
        journal: None,
        check_space: false,
        password: password.map(zs_core::Password::new),
    };
    let src: Arc<dyn RangeSource> = counting.clone();
    let result = extract_sevenz(src, opts).await;
    let warnings = progress.0.lock().unwrap().clone();
    Out {
        result,
        dir,
        requests: counting.requests(),
        warnings,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_encrypted_archive_asks_for_a_password_and_writes_nothing() {
    let f = files(3);
    for header in [false, true] {
        let o = extract_pw(sevenz_encrypted(&items(&f), "secret", header), None).await;
        assert!(
            matches!(o.result, Err(Error::PasswordRequired)),
            "header_encrypted={header}: {:?}",
            o.result
        );
        assert!(o.tree().is_empty(), "nothing may be written");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_password_is_reported_as_wrong_and_leaves_no_file() {
    let f = files(3);
    for header in [false, true] {
        for inner in [EncoderMethod::LZMA2, EncoderMethod::COPY] {
            let bytes = sevenz_encrypted_with(&items(&f), "secret", header, 0, inner);
            let o = extract_pw(bytes, Some("not-it")).await;
            assert!(
                matches!(o.result, Err(Error::WrongPassword)),
                "header_encrypted={header} inner={inner:?}: {:?}",
                o.result
            );
            // A folder may have been made, but no file.
            let files: Vec<_> = o.tree().into_keys().filter(|k| !k.ends_with('/')).collect();
            assert!(files.is_empty(), "no partial file: {:?}", files);
        }
    }
}

/// With the right password, damage found after some files came out right is damage; only
/// damage at the very start looks like a wrong password.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damage_after_the_password_proved_right_is_not_blamed_on_the_password() {
    let f = files(6);
    let total: usize = f.iter().map(|(_, d)| d.len()).sum();
    let bytes = sevenz_encrypted_with(&items(&f), "secret", false, 0, EncoderMethod::COPY);
    // The data starts after the 32-byte signature header; flip a byte near its end.
    let mut late = bytes.clone();
    late[32 + total - 24] ^= 0x55;
    let o = extract_pw(late, Some("secret")).await;
    assert!(
        matches!(
            o.result,
            Err(Error::CrcMismatch { .. }) | Err(Error::Corrupt(_))
        ),
        "{:?}",
        o.result
    );
    // The files before the damage were written and are right.
    assert!(!o.tree().is_empty());

    // The same damage at the very start cannot be told from a wrong password.
    let mut early = bytes;
    early[32 + 4] ^= 0x55;
    let o = extract_pw(early, Some("secret")).await;
    assert!(
        matches!(o.result, Err(Error::WrongPassword)),
        "{:?}",
        o.result
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_right_password_extracts_every_kind_of_encrypted_archive() {
    let f = files(6);
    for header in [false, true] {
        for (per, inner) in [
            (0, EncoderMethod::LZMA2),
            (1, EncoderMethod::LZMA2),
            (2, EncoderMethod::COPY),
        ] {
            let bytes = sevenz_encrypted_with(&items(&f), "secret", header, per, inner);
            let o = extract_pw(bytes, Some("secret")).await;
            o.result.as_ref().unwrap_or_else(|e| {
                panic!("header={header} per_folder={per} inner={inner:?}: {e:?}")
            });
            assert_eq!(o.tree(), expect(&f), "header={header} per_folder={per}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_password_with_accents_and_a_password_on_a_plain_archive_are_fine() {
    let f = files(2);
    let o = extract_pw(
        sevenz_encrypted(&items(&f), "pässwörd-é", true),
        Some("pässwörd-é"),
    )
    .await;
    o.result.as_ref().unwrap();
    assert_eq!(o.tree(), expect(&f));
    // A password nobody asked for changes nothing.
    let o = extract_pw(sevenz(&items(&f), 1, lzma2()), Some("unused")).await;
    o.result.as_ref().unwrap();
    assert_eq!(o.tree(), expect(&f));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn path_traversal_is_rejected_before_any_data_is_downloaded() {
    let f = vec![
        ("ok.txt".to_string(), compressible(1, 50_000)),
        ("../evil.txt".to_string(), compressible(2, 50_000)),
    ];
    let o = extract(sevenz(&items(&f), 1, lzma2())).await;
    assert!(
        matches!(o.result, Err(Error::UnsafePath(_))),
        "{:?}",
        o.result
    );
    assert!(o.tree().is_empty(), "no file or directory may exist");
    assert!(!o.dir.path().join("evil.txt").exists());
    assert!(
        o.requests <= 4,
        "only the header may be fetched, got {}",
        o.requests
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_corrupt_crc_fails_and_removes_the_file() {
    let data = pseudo_random(9, 40_000);
    let it = vec![Item::File("a.bin", data.clone())];
    let mut bytes = sevenz(&it, 1, method(EncoderMethod::COPY));
    // The stored data starts right after the 32-byte signature header.
    bytes[32 + 20_000] ^= 0x55;
    let o = extract(bytes).await;
    assert!(matches!(o.result, Err(Error::Corrupt(_))), "{:?}", o.result);
    assert!(
        !o.dest().join("a.bin").exists(),
        "the bad file must not stay"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limits_apply_before_anything_is_written() {
    let f = files(10);
    let bytes = sevenz(&items(&f), 1, lzma2());
    let cfg = Config {
        max_entries: 3,
        ..small_cfg()
    };
    let o = extract_with(bytes.clone(), cfg).await;
    assert!(
        matches!(o.result, Err(Error::LimitExceeded(_))),
        "{:?}",
        o.result
    );
    assert!(o.tree().is_empty());
    let cfg = Config {
        max_entry_uncompressed: 10_000,
        ..small_cfg()
    };
    let o = extract_with(bytes, cfg).await;
    assert!(
        matches!(o.result, Err(Error::LimitExceeded(_))),
        "{:?}",
        o.result
    );
    assert!(o.tree().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_multi_megabyte_solid_folder_streams_through_a_small_window() {
    let f: Vec<(String, Vec<u8>)> = (0..6)
        .map(|i| (format!("big{i}.bin"), pseudo_random(100 + i, 1_000_000)))
        .collect();
    let o = extract(sevenz(&items(&f), 0, method(EncoderMethod::COPY))).await;
    o.result.as_ref().unwrap();
    assert_eq!(o.tree(), expect(&f));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn garbage_and_truncated_files_fail_cleanly() {
    let o = extract(vec![0u8; 100]).await;
    assert!(
        matches!(o.result, Err(Error::Unsupported(_))),
        "{:?}",
        o.result
    );
    let f = files(5);
    let bytes = sevenz(&items(&f), 1, lzma2());
    let o = extract(bytes[..bytes.len() - 40].to_vec()).await;
    assert!(matches!(o.result, Err(Error::Corrupt(_))), "{:?}", o.result);
    let o = extract(bytes[..20].to_vec()).await;
    assert!(matches!(o.result, Err(Error::Corrupt(_))), "{:?}", o.result);
}

// --- Continuing after an interrupted run -------------------------------------------------

use std::sync::atomic::{AtomicU64, Ordering};
use zs_core::{ByteRange, ByteStream, SourceIdentity};
use zs_zip::JournalOptions;

/// A source that counts the bytes it serves.
struct Tally {
    inner: MemSource,
    served: AtomicU64,
}

#[async_trait::async_trait]
impl RangeSource for Tally {
    fn identity(&self) -> &SourceIdentity {
        self.inner.identity()
    }
    async fn read_range(&self, range: ByteRange) -> Result<bytes::Bytes> {
        self.served.fetch_add(range.len(), Ordering::Relaxed);
        self.inner.read_range(range).await
    }
    async fn read_suffix(&self, n: u64) -> Result<bytes::Bytes> {
        self.inner.read_suffix(n).await
    }
    async fn open_full_stream(&self) -> Result<ByteStream> {
        self.inner.open_full_stream().await
    }
}

#[derive(Default)]
struct Resumes(AtomicU64);
impl ProgressSink for Resumes {
    fn on_event(&self, ev: ProgressEvent) {
        if let ProgressEvent::Resumed { compressed, .. } = ev {
            self.0.store(compressed, Ordering::Relaxed);
        }
    }
}

struct Again {
    result: Result<ExtractReport>,
    /// Bytes of the archive the run fetched, header included.
    served: u64,
    /// Packed bytes the run did not need to fetch because their folder was finished.
    skipped_pack: u64,
}

async fn again(bytes: &[u8], dest: &Path, jo: JournalOptions) -> Again {
    let src = Arc::new(Tally {
        inner: MemSource::new(bytes.to_vec()).with_etag("\"one\""),
        served: AtomicU64::new(0),
    });
    let progress = Arc::new(Resumes::default());
    let opts = ExtractOptions {
        cfg: small_cfg(),
        dest: dest.to_path_buf(),
        sink: SinkOptions::default(),
        progress: progress.clone(),
        cancel: CancellationToken::new(),
        journal: Some(jo),
        check_space: false,
        password: None,
    };
    let result = extract_sevenz(src.clone(), opts).await;
    Again {
        result,
        served: src.served.load(Ordering::Relaxed),
        skipped_pack: progress.0.load(Ordering::Relaxed),
    }
}

/// Flips a byte inside the data of the file at `at` (the archive holds stored data, in order,
/// right after the 32-byte signature header), so decoding fails when it reaches that file.
fn damage(bytes: &[u8], sizes: &[usize], at: usize) -> Vec<u8> {
    let mut b = bytes.to_vec();
    let start = 32 + sizes[..at].iter().sum::<usize>();
    b[start + sizes[at] / 2] ^= 0xff;
    b
}

fn random_files(n: usize, size: usize) -> Vec<(String, Vec<u8>)> {
    (0..n)
        .map(|i| {
            (
                format!("d{}/f{i}.bin", i % 3),
                pseudo_random(100 + i as u64, size),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_non_solid_archive_skips_the_folders_that_were_finished_and_does_not_fetch_them() {
    let f = random_files(12, 400_000);
    let good = sevenz(&items(&f), 1, method(EncoderMethod::COPY));
    let sizes: Vec<usize> = f.iter().map(|(_, d)| d.len()).collect();
    let bad = damage(&good, &sizes, f.len() - 1);
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("out");

    let first = again(&bad, &dest, JournalOptions::default()).await;
    assert!(
        matches!(first.result, Err(Error::Corrupt(_))),
        "{:?}",
        first.result
    );
    assert!(dest.join(".zipstream").is_dir(), "the journal is kept");

    let second = again(&good, &dest, JournalOptions::default()).await;
    let r = second.result.unwrap();
    assert_eq!(r.files, 12);
    assert!(r.resumed_files >= 3 && r.resumed_files < 12, "{r:?}");
    assert_eq!(
        r.resumed_bytes + r.bytes_written,
        f.iter().map(|(_, d)| d.len() as u64).sum::<u64>()
    );
    assert!(
        second.skipped_pack >= good.len() as u64 / 4,
        "{}",
        second.skipped_pack
    );
    // Reading the header costs up to two 1 MiB windows; beyond that only the folders that
    // were not finished are fetched.
    let header_windows = 2 * 1024 * 1024;
    assert!(
        second.served <= header_windows + (good.len() as u64 - second.skipped_pack) + 64 * 1024,
        "finished folders are not fetched again: served {} with {} skipped of {}",
        second.served,
        second.skipped_pack,
        good.len()
    );
    assert!(
        second.served < first.served,
        "the second run fetched less than the first ({} vs {})",
        second.served,
        first.served
    );
    let mut t = tree(&dest);
    assert!(
        !t.keys().any(|k| k.starts_with(".zipstream")),
        "journal removed"
    );
    t.retain(|k, _| !k.starts_with(".zipstream"));
    assert_eq!(t, expect(&f));
}

#[tokio::test]
async fn a_solid_archive_decodes_through_finished_files_without_writing_them_again() {
    let f = random_files(6, 100_000);
    let good = sevenz(&items(&f), 0, method(EncoderMethod::COPY));
    let sizes: Vec<usize> = f.iter().map(|(_, d)| d.len()).collect();
    let bad = damage(&good, &sizes, f.len() - 1);
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("out");

    let first = again(&bad, &dest, JournalOptions::default()).await;
    assert!(
        matches!(first.result, Err(Error::Corrupt(_))),
        "{:?}",
        first.result
    );
    // The failing file left nothing behind.
    assert!(!dest.join(&f[5].0).exists());

    // Same-size garbage in a finished file: a run that skipped it leaves it alone.
    std::fs::write(dest.join(&f[0].0), vec![b'X'; 100_000]).unwrap();
    let second = again(&good, &dest, JournalOptions::default()).await;
    let r = second.result.unwrap();
    assert_eq!((r.files, r.resumed_files), (6, 5), "{r:?}");
    assert_eq!(r.bytes_written, 100_000);
    assert_eq!(
        second.skipped_pack, 0,
        "one solid folder is read again from its start"
    );
    assert_eq!(
        std::fs::read(dest.join(&f[0].0)).unwrap(),
        vec![b'X'; 100_000]
    );
    for (n, data) in f.iter().skip(1) {
        assert_eq!(&std::fs::read(dest.join(n)).unwrap(), data, "{n}");
    }
}

#[tokio::test]
async fn verify_and_restart_rewrite_a_changed_finished_file() {
    let f = random_files(6, 100_000);
    let good = sevenz(&items(&f), 0, method(EncoderMethod::COPY));
    let sizes: Vec<usize> = f.iter().map(|(_, d)| d.len()).collect();
    let bad = damage(&good, &sizes, f.len() - 1);
    for (verify, restart) in [(true, false), (false, true)] {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("out");
        let _ = again(&bad, &dest, JournalOptions::default()).await;
        std::fs::write(dest.join(&f[0].0), vec![b'X'; 100_000]).unwrap();
        let jo = JournalOptions {
            verify,
            restart,
            ..JournalOptions::default()
        };
        let r = again(&good, &dest, jo).await.result.unwrap();
        assert_eq!(r.files, 6);
        assert_eq!(
            std::fs::read(dest.join(&f[0].0)).unwrap(),
            f[0].1,
            "verify={verify} restart={restart}"
        );
        assert_eq!(r.resumed_files, if restart { 0 } else { 4 }, "{r:?}");
    }
}

#[tokio::test]
async fn a_journal_from_a_different_archive_is_refused() {
    let f = random_files(4, 50_000);
    let good = sevenz(&items(&f), 0, method(EncoderMethod::COPY));
    let sizes: Vec<usize> = f.iter().map(|(_, d)| d.len()).collect();
    let bad = damage(&good, &sizes, 3);
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("out");
    let _ = again(&bad, &dest, JournalOptions::default()).await;

    // Another archive: same names, different contents.
    let other_files: Vec<(String, Vec<u8>)> = f
        .iter()
        .map(|(n, d)| (n.clone(), d.iter().map(|b| b ^ 0x5a).collect()))
        .collect();
    let other = sevenz(&items(&other_files), 0, method(EncoderMethod::COPY));
    let r = again(&other, &dest, JournalOptions::default()).await;
    assert!(
        matches!(r.result, Err(Error::RemoteChanged)),
        "{:?}",
        r.result
    );
}

#[tokio::test]
async fn a_finished_run_leaves_no_journal_and_a_second_run_over_it_conflicts_as_before() {
    let f = random_files(3, 20_000);
    let good = sevenz(&items(&f), 1, lzma2());
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("out");
    let r = again(&good, &dest, JournalOptions::default())
        .await
        .result
        .unwrap();
    assert_eq!((r.files, r.resumed_files), (3, 0));
    assert!(!dest.join(".zipstream").exists());
    let again_ = again(&good, &dest, JournalOptions::default()).await;
    assert!(
        again_.result.is_err(),
        "existing files are not overwritten without a journal"
    );
}
