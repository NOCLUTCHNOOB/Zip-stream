use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use sevenz_rust2::EncoderMethod;
use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, ProgressEvent, ProgressSink, RangeSource, Result};
use zs_sink::SinkOptions;
use zs_stream::extract_sevenz;
use zs_testkit::fixtures::{compressible, pseudo_random};
use zs_testkit::sevenz::{lzma2, method, sevenz, sevenz_encrypted, Item};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encrypted_content_and_encrypted_header_are_unsupported() {
    let f = files(3);
    for header in [false, true] {
        let o = extract(sevenz_encrypted(&items(&f), "secret", header)).await;
        match &o.result {
            Err(Error::Unsupported(m)) => assert!(m.contains("encrypted"), "{m}"),
            other => panic!("header_encrypted={header}: {other:?}"),
        }
        assert!(o.tree().is_empty(), "nothing may be written");
    }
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
