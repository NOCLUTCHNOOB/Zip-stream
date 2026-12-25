//! A big file inside a zip that was half done when the run ended continues where it was.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Error, ProgressEvent, ProgressSink, RangeSource, Result,
    SourceIdentity,
};
use zs_sink::SinkOptions;
use zs_testkit::fixtures::{compressible, pseudo_random, zip_deflate, zip_stored, zip_zstd};
use zs_testkit::MemSource;
use zs_zip::{extract_zip, plan_zip, ExtractOptions, ExtractReport, JournalOptions};

const MIB: u64 = 1024 * 1024;
/// As `cut`: stop after about 60% of the archive has been served, from wherever.
const BUDGET_MODE: u64 = u64::MAX - 1;

/// Serves a zip until `cut`, then stops the run (as pressing Stop or closing the app would).
/// It cancels instead of failing: the reader retries a failing block a random number of
/// times near the end, which would make these tests slow and unpredictable.
struct Cut {
    inner: MemSource,
    cut: u64,
    served: AtomicU64,
    stop: CancellationToken,
    /// Also stop once this much has been served, wherever it was read from.
    budget: u64,
}

#[async_trait::async_trait]
impl RangeSource for Cut {
    fn identity(&self) -> &SourceIdentity {
        self.inner.identity()
    }
    async fn read_range(&self, range: ByteRange) -> Result<bytes::Bytes> {
        // The directory at the end stays readable.
        let spent = self.served.load(Ordering::Relaxed) >= self.budget;
        if spent || range.end > self.cut && range.end < self.identity().total_len - 4096 {
            self.stop.cancel();
            return Err(Error::Cancelled);
        }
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
struct Seen {
    already: AtomicU64,
}

impl ProgressSink for Seen {
    fn on_event(&self, e: ProgressEvent) {
        if let ProgressEvent::Resumed { compressed, .. } = e {
            self.already.store(compressed, Ordering::Relaxed);
        }
    }
}

fn config() -> Config {
    Config {
        block_size: 64 * 1024,
        window_bytes: 1024 * 1024,
        batch_target: 256 * 1024,
        checkpoint_min: MIB,
        checkpoint_every: MIB / 2,
        ..Config::default()
    }
}

struct Run {
    result: Result<ExtractReport>,
    served: u64,
    already: u64,
}

async fn run_with(zip: &[u8], dest: &Path, cut: u64, restart: bool) -> Run {
    run_all(zip, dest, cut, restart, |_| {}).await
}

async fn run_cfg(zip: &[u8], dest: &Path, cut: u64, tweak: impl FnOnce(&mut Config)) -> Run {
    run_all(zip, dest, cut, false, tweak).await
}

async fn run_all(
    zip: &[u8],
    dest: &Path,
    cut: u64,
    restart: bool,
    tweak: impl FnOnce(&mut Config),
) -> Run {
    let stop = CancellationToken::new();
    let src = Arc::new(Cut {
        inner: MemSource::new(zip.to_vec()).with_etag("\"one\""),
        cut,
        served: AtomicU64::new(0),
        stop: stop.clone(),
        budget: if cut == BUDGET_MODE {
            zip.len() as u64 * 6 / 10
        } else {
            u64::MAX
        },
    });
    let seen = Arc::new(Seen::default());
    let mut cfg = config();
    tweak(&mut cfg);
    let result = match plan_zip(&*src, &cfg).await {
        Ok(plan) => {
            extract_zip(
                src.clone(),
                plan,
                ExtractOptions {
                    cfg,
                    dest: dest.to_path_buf(),
                    sink: SinkOptions::default(),
                    progress: seen.clone(),
                    cancel: stop,
                    journal: Some(JournalOptions {
                        restart,
                        overwrite: false,
                        verify: false,
                        durable: false,
                    }),
                    check_space: false,
                    password: None,
                },
            )
            .await
        }
        Err(e) => Err(e),
    };
    Run {
        result,
        served: src.served.load(Ordering::Relaxed),
        already: seen.already.load(Ordering::Relaxed),
    }
}

async fn run(zip: &[u8], dest: &Path, cut: u64) -> Run {
    run_with(zip, dest, cut, false).await
}

fn partial_len(dest: &Path, name: &str) -> u64 {
    kept_len(dest, name, "zspart")
}

fn kept_len(dest: &Path, name: &str, suffix: &str) -> u64 {
    std::fs::metadata(dest.join(format!("{name}.{suffix}")))
        .map(|m| m.len())
        .unwrap_or(0)
}

/// Interrupts at each point of `cuts` (fractions of the archive) in turn, then finishes.
async fn interrupted(zip: Vec<u8>, want: &[u8], cuts: &[f64]) {
    interrupted_with(zip, want, cuts, "zspart").await;
}

/// As `interrupted`; `suffix` is the working file that holds what was kept.
async fn interrupted_with(zip: Vec<u8>, want: &[u8], cuts: &[f64], suffix: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let len = zip.len() as u64;
    for part in cuts {
        let cut = (len as f64 * part) as u64;
        let r = run(&zip, &dest, cut).await;
        assert!(r.result.is_err(), "cut at {part} did not interrupt");
        assert!(!dest.join("big.bin").exists(), "looks finished at {part}");
        // (The file can be shorter than at the last stop: what came after the saved
        // position is cut off when a run continues, and written again.)
        assert!(
            kept_len(&dest, "big.bin", suffix) > 0,
            "nothing kept at {part}"
        );
    }
    let last = *cuts.last().unwrap();
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), want);
    assert!(!dest.join("big.bin.zspart").exists());
    assert!(!dest.join("big.bin.zscache").exists());
    assert!(!dest.join(".zipstream").exists());
    // Most of what came before the last cut is not fetched again.
    let enough = (len as f64 * last) as u64 - 2 * MIB;
    assert!(r.already >= enough, "resumed at {} of {len}", r.already);
    assert!(r.served <= len - r.already + MIB, "fetched {}", r.served);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stored_file_continues() {
    let data = pseudo_random(1, 12 * MIB as usize);
    let zip = zip_stored(&[("big.bin", data.clone())]);
    interrupted(zip, &data, &[0.4, 0.8]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_big_files_in_progress_each_continue() {
    // Many small files, then three big ones that are written at the same time.
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..30u64 {
        files.push((format!("dir/small{i:02}.bin"), pseudo_random(i, 20_000)));
    }
    files.push(("big/a.bin".into(), pseudo_random(21, 14 * MIB as usize)));
    files.push(("big/b.bin".into(), compressible(22, 24 * MIB as usize)));
    files.push(("big/c.bin".into(), pseudo_random(23, 6 * MIB as usize)));
    let refs: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, d)| (n.as_str(), d.clone())).collect();
    let zip = zip_deflate(&refs);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let len = zip.len() as u64;
    let r = run(&zip, &dest, BUDGET_MODE).await;
    assert!(r.result.is_err());
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert!(r.already >= len / 3, "resumed at {} of {len}", r.already);
    for (name, data) in &files {
        assert_eq!(&std::fs::read(dest.join(name)).unwrap(), data, "{name}");
    }
    assert!(!dest.join(".zipstream").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_stored_file_is_kept_up_to_the_stop() {
    // Positions are only saved at stops here, never on the way.
    let data = pseudo_random(11, 12 * MIB as usize);
    let zip = zip_stored(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let len = zip.len() as u64;
    let r = run_cfg(&zip, &dest, len * 6 / 10, |c| c.checkpoint_every = 1 << 40).await;
    assert!(r.result.is_err());
    let r = run_cfg(&zip, &dest, u64::MAX, |c| c.checkpoint_every = 1 << 40).await;
    r.result.unwrap();
    assert!(r.already >= len / 3, "resumed at {} of {len}", r.already);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deflated_file_continues() {
    let data = compressible(2, 40 * MIB as usize);
    let zip = zip_deflate(&[("big.bin", data.clone())]);
    interrupted(zip, &data, &[0.3, 0.55, 0.8]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deflate_continues_from_many_different_places() {
    // Text and noise in turns, so there are blocks of every kind.
    let mut data = Vec::new();
    for i in 0..12u64 {
        data.extend(compressible(i, MIB as usize));
        data.extend(pseudo_random(i, MIB as usize / 3));
    }
    let zip = zip_deflate(&[("big.bin", data.clone())]);
    let cuts: Vec<f64> = (4..20).map(|i| f64::from(i) / 20.0).collect();
    interrupted(zip, &data, &cuts).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_around_the_big_one_are_unaffected() {
    let big = pseudo_random(3, 8 * MIB as usize);
    let small = compressible(4, 1000);
    let zip = zip_deflate(&[
        ("a.txt", small.clone()),
        ("big.bin", big.clone()),
        ("z.txt", small.clone()),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    assert!(run(&zip, &dest, zip.len() as u64 / 2).await.result.is_err());
    run(&zip, &dest, u64::MAX).await.result.unwrap();
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), small);
    assert_eq!(std::fs::read(dest.join("z.txt")).unwrap(), small);
}

async fn half_done(zip: &[u8], dest: &Path) {
    assert!(run(zip, dest, zip.len() as u64 / 2).await.result.is_err());
    assert!(partial_len(dest, "big.bin") > MIB);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_partial_file_is_written_again() {
    let data = pseudo_random(5, 8 * MIB as usize);
    let zip = zip_stored(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    half_done(&zip, &dest).await;
    let part = dest.join("big.bin.zspart");
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&part, bytes).unwrap();
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert_eq!(r.already, 0);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_appeared_meanwhile_is_not_replaced() {
    let data = pseudo_random(6, 8 * MIB as usize);
    let zip = zip_stored(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    half_done(&zip, &dest).await;
    std::fs::write(dest.join("big.bin"), b"mine").unwrap();
    let r = run(&zip, &dest, u64::MAX).await;
    assert!(r.result.unwrap_err().to_string().contains("already exists"));
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), b"mine");
    assert!(partial_len(&dest, "big.bin") > MIB, "progress is kept");
    // Once it is out of the way, the run continues.
    std::fs::remove_file(dest.join("big.bin")).unwrap();
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert!(r.already > MIB);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_begins_again() {
    let data = pseudo_random(7, 8 * MIB as usize);
    let zip = zip_stored(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    half_done(&zip, &dest).await;
    let r = run_with(&zip, &dest, u64::MAX, true).await;
    r.result.unwrap();
    assert_eq!(r.already, 0);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
    assert!(!dest.join("big.bin.zspart").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_data_leaves_nothing_behind() {
    let data = compressible(8, 24 * MIB as usize);
    let mut zip = zip_deflate(&[("big.bin", data)]);
    let at = zip.len() * 3 / 4;
    for b in &mut zip[at..at + 64] {
        *b = 0xff;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = run(&zip, &dest, u64::MAX).await;
    assert!(r.result.is_err());
    assert!(!dest.join("big.bin").exists());
    assert!(!dest.join("big.bin.zspart").exists());
}

/// Zstd data that does not shrink much, with some that does.
fn zstd_data(seed: u64) -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..10u64 {
        data.extend(compressible(seed + i, MIB as usize));
        data.extend(pseudo_random(seed + i, MIB as usize));
    }
    data
}

#[tokio::test(flavor = "multi_thread")]
async fn a_zstd_file_continues() {
    let data = zstd_data(30);
    let zip = zip_zstd(&[("big.bin", data.clone())]);
    interrupted_with(zip, &data, &[0.3, 0.6, 0.85], "zscache").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_zstd_file_keeps_only_its_compressed_data() {
    let data = zstd_data(40);
    let zip = zip_zstd(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    assert!(run(&zip, &dest, zip.len() as u64 / 2).await.result.is_err());
    assert!(kept_len(&dest, "big.bin", "zscache") > MIB);
    assert!(!dest.join("big.bin.zspart").exists());
    assert!(!dest.join("big.bin").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_zstd_file_is_kept_up_to_the_stop() {
    // Positions are only saved at stops here, never on the way.
    let data = zstd_data(50);
    let zip = zip_zstd(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let len = zip.len() as u64;
    let r = run_cfg(&zip, &dest, len * 6 / 10, |c| c.checkpoint_every = 1 << 40).await;
    assert!(r.result.is_err());
    let r = run_cfg(&zip, &dest, u64::MAX, |c| c.checkpoint_every = 1 << 40).await;
    r.result.unwrap();
    assert!(r.already >= len / 3, "resumed at {} of {len}", r.already);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_kept_zstd_file_starts_again() {
    let data = zstd_data(60);
    let zip = zip_zstd(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    assert!(run(&zip, &dest, zip.len() as u64 / 2).await.result.is_err());
    let kept = dest.join("big.bin.zscache");
    let mut bytes = std::fs::read(&kept).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&kept, bytes).unwrap();
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert_eq!(r.already, 0);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
    assert!(!dest.join("big.bin.zscache").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_drops_the_kept_zstd_data() {
    let data = zstd_data(70);
    let zip = zip_zstd(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    assert!(run(&zip, &dest, zip.len() as u64 / 2).await.result.is_err());
    let r = run_with(&zip, &dest, u64::MAX, true).await;
    r.result.unwrap();
    assert_eq!(r.already, 0);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
    assert!(!dest.join("big.bin.zscache").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_zstd_data_leaves_nothing_behind() {
    let data = zstd_data(80);
    let mut zip = zip_zstd(&[("big.bin", data)]);
    let at = zip.len() * 3 / 4;
    for b in &mut zip[at..at + 64] {
        *b = 0xff;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = run(&zip, &dest, u64::MAX).await;
    assert!(r.result.is_err());
    assert!(!dest.join("big.bin").exists());
    assert!(!dest.join("big.bin.zspart").exists());
    assert!(!dest.join("big.bin.zscache").exists());
    // And a later run does not trust anything left from this one.
    let r = run(&zip, &dest, u64::MAX).await;
    assert!(r.result.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_zstd_file_continues() {
    let data = zstd_data(90);
    let zip = zip_zstd(&[
        ("a/small.txt", compressible(1, 500)),
        ("a/b/big.bin", data.clone()),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    assert!(run(&zip, &dest, zip.len() as u64 / 2).await.result.is_err());
    assert!(kept_len(&dest, "a/b/big.bin", "zscache") > 0);
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert!(r.already > MIB);
    assert_eq!(std::fs::read(dest.join("a/b/big.bin")).unwrap(), data);
    assert!(!dest.join("a/b/big.bin.zscache").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn zstd_data_that_does_not_fit_the_extra_space_starts_again() {
    let data = zstd_data(100);
    let zip = zip_zstd(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let half = zip.len() as u64 / 2;
    // The whole compressed entry (about 10 MiB) has to fit.
    let r = run_cfg(&zip, &dest, half, |c| c.extra_space = 2 * MIB).await;
    assert!(r.result.is_err());
    assert!(
        !dest.join("big.bin.zscache").exists(),
        "kept more than allowed"
    );
    assert!(!dest.join("big.bin.zspart").exists());
    let r = run_cfg(&zip, &dest, u64::MAX, |c| c.extra_space = 2 * MIB).await;
    r.result.unwrap();
    assert_eq!(r.already, 0);
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
    // No extra space at all behaves the same.
    let dest = tmp.path().join("none");
    let r = run_cfg(&zip, &dest, half, |c| c.extra_space = 0).await;
    assert!(r.result.is_err());
    assert!(!dest.join("big.bin.zscache").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_extra_space_is_shared_by_the_entries_in_progress() {
    let (a, b) = (zstd_data(110), zstd_data(120));
    let zip = zip_zstd(&[("a.bin", a.clone()), ("b.bin", b.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    // Room for one of them (each is about 10 MiB compressed), not both.
    let limit = 12 * MIB;
    let r = run_cfg(&zip, &dest, BUDGET_MODE, |c| c.extra_space = limit).await;
    assert!(r.result.is_err());
    let kept: u64 = ["a.bin", "b.bin"]
        .iter()
        .map(|n| kept_len(&dest, n, "zscache"))
        .sum();
    assert!(kept > 0, "nothing was kept");
    assert!(kept <= limit, "kept {kept} bytes, limit {limit}");
    let r = run_cfg(&zip, &dest, u64::MAX, |c| c.extra_space = limit).await;
    r.result.unwrap();
    assert_eq!(std::fs::read(dest.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(dest.join("b.bin")).unwrap(), b);
    for n in [
        "a.bin.zscache",
        "b.bin.zscache",
        "a.bin.zspart",
        "b.bin.zspart",
    ] {
        assert!(!dest.join(n).exists(), "{n} left behind");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_named_like_a_working_file_does_not_stop_the_run() {
    // `big.bin.zspart/` is a folder of the archive: the big file must not be written under
    // that name, and it still has to come out right.
    let data = pseudo_random(21, 12 * MIB as usize);
    let zip = zip_stored(&[("big.bin", data.clone()), ("big.bin.zspart/", Vec::new())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
    assert!(dest.join("big.bin.zspart").is_dir());
}

#[tokio::test(flavor = "multi_thread")]
async fn entry_names_that_the_sanitiser_changes_still_count_as_taken() {
    // `./big.bin.zspart` is written as `big.bin.zspart`, and `big.bin.zspart\inner.txt` puts a
    // folder there: either way the big file must not use that working name.
    let data = pseudo_random(51, 12 * MIB as usize);
    for odd in [
        "./big.bin.zspart",
        "big.bin.zspart\\inner.txt",
        "x//../big.bin.zspart",
    ] {
        let zip = zip_stored(&[("big.bin", data.clone()), (odd, b"mine".to_vec())]);
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = run(&zip, &dest, u64::MAX).await;
        if odd.starts_with("x//") {
            // `..` is refused outright: nothing may be written.
            assert!(r.result.is_err(), "{odd}");
            continue;
        }
        r.result.unwrap_or_else(|e| panic!("{odd}: {e}"));
        assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data, "{odd}");
        assert!(dest.join("big.bin.zspart").exists(), "{odd}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cache_file_of_the_users_is_not_deleted() {
    // A file of the user's named like the cache cannot be used as one, so this entry just
    // cannot be continued; the file must be left alone.
    let data = pseudo_random(52, 20 * MIB as usize);
    let zip = zip_zstd(&[("big.bin", data.clone())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("big.bin.zscache"), b"the user's own file").unwrap();
    let r = run(&zip, &dest, u64::MAX).await;
    r.result.unwrap();
    assert_eq!(std::fs::read(dest.join("big.bin")).unwrap(), data);
    assert_eq!(
        std::fs::read(dest.join("big.bin.zscache")).unwrap(),
        b"the user's own file"
    );
}

/// Sets the unix mode of one entry in the central directory.
#[cfg(unix)]
fn chmod(zip: &mut [u8], name: &str, mode: u32) {
    let mut i = 0;
    while i + 46 < zip.len() {
        let n = name.len();
        if zip[i..i + 4] == *b"PK\x01\x02"
            && u16::from_le_bytes([zip[i + 28], zip[i + 29]]) as usize == n
            && &zip[i + 46..i + 46 + n] == name.as_bytes()
        {
            zip[i + 38..i + 42].copy_from_slice(&((0o100000 | mode) << 16).to_le_bytes());
            return;
        }
        i += 1;
    }
    panic!("no such entry");
}

#[cfg(unix)]
fn assert_read_only(dest: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::metadata(dest.join("empty")).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o444);
}

#[cfg(unix)]
fn readonly_zip() -> Vec<u8> {
    let mut zip = zip_stored(&[
        ("empty", vec![]),
        ("small.txt", pseudo_random(2, 300_000)),
        ("big.bin", pseudo_random(1, 8 * MIB as usize)),
    ]);
    chmod(&mut zip, "empty", 0o444);
    chmod(&mut zip, "small.txt", 0o444);
    zip
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_empty_file_does_not_stop_a_resume() {
    let zip = readonly_zip();
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    assert!(run(&zip, &dest, zip.len() as u64 / 2).await.result.is_err());
    assert_read_only(&dest);
    run(&zip, &dest, u64::MAX).await.result.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn restart_replaces_read_only_files() {
    let zip = readonly_zip();
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    assert!(run(&zip, &dest, zip.len() as u64 / 2).await.result.is_err());
    run_with(&zip, &dest, u64::MAX, true).await.result.unwrap();
}

/// The big file's name is taken while it is being written; the user then moves theirs away.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_read_only_working_file_can_still_be_continued() {
    struct Intrude(std::path::PathBuf);
    impl ProgressSink for Intrude {
        fn on_event(&self, e: ProgressEvent) {
            if matches!(e, ProgressEvent::BytesFetched(_)) {
                let _ = std::fs::write(&self.0, b"mine");
            }
        }
    }
    let mut zip = zip_stored(&[("big.bin", pseudo_random(1, 8 * MIB as usize))]);
    chmod(&mut zip, "big.bin", 0o444);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let src = Arc::new(MemSource::new(zip.clone()).with_etag("\"one\""));
    let cfg = config();
    let plan = plan_zip(&*src, &cfg).await.unwrap();
    let first = extract_zip(
        src,
        plan,
        ExtractOptions {
            cfg,
            dest: dest.clone(),
            sink: SinkOptions::default(),
            progress: Arc::new(Intrude(dest.join("big.bin"))),
            cancel: CancellationToken::new(),
            journal: Some(JournalOptions::default()),
            check_space: false,
            password: None,
        },
    )
    .await;
    assert!(first.is_err());
    std::fs::remove_file(dest.join("big.bin")).unwrap();
    let again = run(&zip, &dest, u64::MAX).await.result;
    let restart = run_with(&zip, &dest, u64::MAX, true).await.result;
    again.unwrap();
    restart.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn overwrite_leaves_a_users_cache_named_file() {
    let data = compressible(7, 16 * MIB as usize);
    let zip = zip_zstd(&[("big.bin", data)]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::write(dest.join("big.bin.zscache"), b"the user's own").unwrap();
    let src = Arc::new(MemSource::new(zip));
    let mut cfg = config();
    cfg.checkpoint_min = 1;
    let plan = plan_zip(&*src, &cfg).await.unwrap();
    extract_zip(
        src,
        plan,
        ExtractOptions {
            cfg,
            dest: dest.clone(),
            sink: SinkOptions::default(),
            progress: Arc::new(Seen::default()),
            cancel: CancellationToken::new(),
            journal: Some(JournalOptions {
                overwrite: true,
                ..JournalOptions::default()
            }),
            check_space: false,
            password: None,
        },
    )
    .await
    .unwrap();
    assert!(
        dest.join("big.bin.zscache").exists(),
        "deleted the user's file"
    );
}
