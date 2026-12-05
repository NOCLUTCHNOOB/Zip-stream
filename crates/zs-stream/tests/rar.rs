#![cfg(feature = "rar")]
//! RAR through libarchive: fixtures from `tests/fixtures` (provenance in its README).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;
use zs_core::{Config, ProgressEvent, ProgressSink, Result};
use zs_sink::{DestRoot, LimitTracker, SinkOptions};
use zs_stream::meter::Meter;
use zs_stream::rar::{extract_rar_blocking, RarCtx, RarReport};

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
    let mut ctx = RarCtx {
        root: &root,
        meter: &mut meter,
        limits: &limits,
        progress: progress.as_ref(),
        max_entries: cfg.max_entries,
    };
    let result = extract_rar_blocking(std::io::Cursor::new(bytes), &mut ctx);
    let warnings = progress.0.lock().unwrap().clone();
    Out {
        result,
        dir,
        warnings,
    }
}

#[test]
fn explore() {
    for f in [
        "rar4_stored.rar",
        "rar4_solid.rar",
        "rar5_compressed.rar",
        "rar5_solid.rar",
        "rar5_tree.rar",
        "rar5_encrypted.rar",
        "rar5_volume1.rar",
        "rar5_symlinks.rar",
        "rar5_hardlinks.rar",
        "rar5_symlink_traversal.rar",
    ] {
        let o = run_bytes(fixture(f), Config::default());
        let t: Vec<(String, Option<usize>)> = o
            .tree()
            .into_iter()
            .map(|(k, v)| (k, v.map(|v| v.len())))
            .collect();
        println!("{f}: {:?}\n   {t:?}\n   {:?}", o.result, o.warnings);
    }
}

#[test]
fn bare_compress_tools() {
    use compress_tools::{ArchiveContents, ArchiveIteratorBuilder};
    let f = std::env::var("F").unwrap_or("rar5_tree.rar".into());
    let it = ArchiveIteratorBuilder::new(std::io::Cursor::new(fixture(&f)))
        .mtree_format(false)
        .build()
        .unwrap();
    for item in it {
        match item {
            ArchiveContents::StartOfEntry(n, st) => {
                println!(
                    "start {n} mode={:o} size={} nlink={}",
                    st.st_mode, st.st_size, st.st_nlink
                )
            }
            ArchiveContents::DataChunk(d) => println!("chunk {}", d.len()),
            ArchiveContents::EndOfEntry => println!("end"),
            ArchiveContents::Err(e) => println!("err {e:?}"),
        }
    }
}
