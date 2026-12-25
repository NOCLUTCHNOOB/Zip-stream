//! Continuing inside a big 7z folder after a restart: a run is cut off partway, a second run
//! finishes it, and the result must equal the original byte for byte while the second run
//! fetches only what comes after the saved position.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use sevenz_rust2::encoder_options::{EncoderOptions, Lzma2Options};
use sevenz_rust2::{EncoderConfiguration, EncoderMethod};
use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Error, ProgressEvent, ProgressSink, RangeSource, Result,
    SourceIdentity,
};
use zs_sink::{Journal, SinkOptions, JOURNAL_DIR};
use zs_stream::extract_sevenz;
use zs_stream::sevenz::resume::FOLDER_KEY;
use zs_testkit::fixtures::{compressible, pseudo_random};
use zs_testkit::sevenz::{copy, lzma2, sevenz, Item};
use zs_testkit::MemSource;
use zs_zip::{ExtractOptions, ExtractReport, JournalOptions};

/// Reads of at least this size, away from the archive's tail, are the folder's data windows.
const WINDOW: u64 = 32 * 1024;
/// The archive's signature header, which comes before the packed data.
const PACK_START: u64 = 32;

/// A source that stops serving data windows once `budget` bytes of them went out, until the
/// budget is lifted. Every data window requested is noted.
struct Cut {
    inner: MemSource,
    len: u64,
    budget: Mutex<Option<u64>>,
    served: AtomicU64,
    windows: Mutex<Vec<ByteRange>>,
}

impl Cut {
    fn new(bytes: Vec<u8>, budget: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            len: bytes.len() as u64,
            inner: MemSource::new(bytes),
            budget: Mutex::new(budget),
            served: AtomicU64::new(0),
            windows: Mutex::new(Vec::new()),
        })
    }

    /// Lifts the cut and forgets what was requested so far.
    fn mend(&self) {
        *self.budget.lock().unwrap() = None;
        self.windows.lock().unwrap().clear();
    }

    /// The lowest offset a data window was requested from since the last `mend`.
    fn first_window(&self) -> Option<u64> {
        self.windows.lock().unwrap().iter().map(|r| r.start).min()
    }
}

#[async_trait::async_trait]
impl RangeSource for Cut {
    fn identity(&self) -> &SourceIdentity {
        self.inner.identity()
    }
    async fn read_range(&self, range: ByteRange) -> Result<Bytes> {
        // Reads from the very start or up to the archive's tail are the planner reading the
        // header; the folder's data lies in between.
        if range.len() >= WINDOW
            && range.start >= PACK_START
            && range.end <= self.len.saturating_sub(4096)
        {
            if let Some(budget) = *self.budget.lock().unwrap() {
                if self.served.fetch_add(range.len(), Ordering::SeqCst) + range.len() > budget {
                    return Err(Error::Network("connection lost".into()));
                }
            }
            self.windows.lock().unwrap().push(range);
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

#[derive(Default)]
struct Events {
    resumed: Mutex<u64>,
    planned: Mutex<u64>,
    fetched: AtomicU64,
}

impl ProgressSink for Events {
    fn on_event(&self, ev: ProgressEvent) {
        match ev {
            ProgressEvent::Resumed { compressed, .. } => *self.resumed.lock().unwrap() = compressed,
            ProgressEvent::Planned { compressed, .. } => *self.planned.lock().unwrap() = compressed,
            ProgressEvent::BytesFetched(n) => {
                self.fetched.fetch_add(n, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

fn cfg() -> Config {
    Config {
        connections: 4,
        block_size: 64 * 1024,
        window_bytes: 1024 * 1024,
        // Small, so the test archives are worth continuing and positions are saved often.
        checkpoint_min: 64 * 1024,
        checkpoint_every: 256 * 1024,
        ..Config::default()
    }
}

async fn run(
    src: Arc<Cut>,
    dest: &Path,
    cfg: Config,
    journal: JournalOptions,
    events: Arc<Events>,
) -> Result<ExtractReport> {
    let opts = ExtractOptions {
        cfg,
        dest: dest.to_path_buf(),
        sink: SinkOptions::default(),
        progress: events,
        cancel: CancellationToken::new(),
        journal: Some(journal),
        check_space: false,
        password: None,
    };
    let src: Arc<dyn RangeSource> = src;
    extract_sevenz(src, opts).await
}

fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, m: &mut BTreeMap<String, Vec<u8>>) {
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
                walk(root, &p, m);
            } else if !rel.starts_with(JOURNAL_DIR) {
                m.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let mut m = BTreeMap::new();
    walk(root, root, &mut m);
    m
}

fn expect(files: &[(String, Vec<u8>)]) -> BTreeMap<String, Vec<u8>> {
    files.iter().cloned().collect()
}

/// LZMA2 in independent blocks of at least 256 KiB, the way a multi-thread 7-Zip writes it.
fn lzma2_blocks() -> Vec<EncoderConfiguration> {
    vec![
        EncoderConfiguration::new(EncoderMethod::LZMA2).with_options(EncoderOptions::Lzma2(
            Lzma2Options::from_level_mt(0, 2, 256 * 1024),
        )),
    ]
}

/// Half incompressible, half compressible: the first gives uncompressed chunks, the second
/// compressed ones.
fn mixed(seed: u64, len: usize) -> Vec<u8> {
    let mut v = pseudo_random(seed, len / 2);
    v.extend(compressible(seed + 1, len - len / 2));
    v
}

fn pack_len(bytes: &[u8]) -> u64 {
    // For these archives the header is tiny: nearly everything after the signature is data.
    bytes.len() as u64 - PACK_START
}

fn saved(dest: &Path) -> Option<zs_sink::Checkpoint> {
    Journal::checkpoints(&dest.join(JOURNAL_DIR))
        .unwrap()
        .remove(&FOLDER_KEY)
}

fn leftovers(dest: &Path) -> Vec<String> {
    tree(dest)
        .into_keys()
        .filter(|n| n.ends_with(".zspart"))
        .collect()
}

fn items(v: &[(String, Vec<u8>)]) -> Vec<Item<'_>> {
    v.iter().map(|(n, d)| Item::File(n, d.clone())).collect()
}

/// Runs an archive, cuts it after `cut` of its packed bytes, then finishes it. Returns what
/// the second run needed to know.
struct Two {
    first: Result<ExtractReport>,
    second: Result<ExtractReport>,
    /// The saved position after the first run.
    point: Option<zs_sink::Checkpoint>,
    /// Lowest offset the second run fetched data from.
    second_start: Option<u64>,
    resumed: u64,
    planned: u64,
    fetched: u64,
    dest: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

async fn cut_and_finish(bytes: Vec<u8>, cut: f64, journal: JournalOptions) -> Two {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let budget = (pack_len(&bytes) as f64 * cut) as u64;
    let src = Cut::new(bytes, Some(budget));
    let first = run(
        src.clone(),
        &dest,
        cfg(),
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await;
    let point = saved(&dest);
    src.mend();
    let events = Arc::new(Events::default());
    let second = run(src.clone(), &dest, cfg(), journal, events.clone()).await;
    let resumed = *events.resumed.lock().unwrap();
    let planned = *events.planned.lock().unwrap();
    let fetched = events.fetched.load(Ordering::SeqCst);
    Two {
        first,
        second,
        point,
        second_start: src.first_window(),
        resumed,
        planned,
        fetched,
        dest,
        _dir: dir,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_big_lzma2_file_continues_from_its_last_restart_point() {
    let files = vec![("big/disk.img".to_string(), mixed(1, 6_000_000))];
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    let two = cut_and_finish(bytes, 0.6, JournalOptions::default()).await;

    let e = two.first.expect_err("the cut must stop the first run");
    assert!(matches!(e, Error::Network(_)), "{e:?}");
    let point = two.point.expect("a position should have been saved");
    assert!(point.consumed > 0 && point.at > 0, "{point:?}");
    two.second.expect("the second run finishes");

    assert_eq!(tree(&two.dest), expect(&files));
    assert!(leftovers(&two.dest).is_empty(), "no working file is left");
    // Not a byte before the saved place was asked for again.
    let start = two.second_start.expect("the second run fetched data");
    assert!(
        start >= PACK_START + point.consumed,
        "fetched from {start}, saved at {}",
        PACK_START + point.consumed
    );
    assert!(two.resumed >= point.consumed, "{} {point:?}", two.resumed);
    // The progress bar adds up: what was skipped plus what came over the wire is the total.
    assert_eq!(two.resumed + two.fetched, two.planned);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_solid_folder_continues_in_the_middle_and_keeps_the_earlier_files() {
    let files: Vec<(String, Vec<u8>)> = (0..8u64)
        .map(|i| {
            (
                format!("d/f{i}.bin"),
                mixed(10 + i, 700_000 + i as usize * 13),
            )
        })
        .collect();
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    let two = cut_and_finish(bytes, 0.7, JournalOptions::default()).await;

    two.first.expect_err("cut");
    let point = two.point.expect("a position");
    two.second.expect("finished");
    assert_eq!(tree(&two.dest), expect(&files));
    assert!(leftovers(&two.dest).is_empty());
    let start = two.second_start.unwrap();
    assert!(start >= PACK_START + point.consumed, "{start} {point:?}");
    // Several files came before it: the second run never fetched their data.
    assert!(point.at > 2 * 700_000, "{point:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_uncompressed_folder_continues_anywhere() {
    let files = vec![("raw.bin".to_string(), pseudo_random(5, 4_000_000))];
    let bytes = sevenz(&items(&files), 0, copy());
    let two = cut_and_finish(bytes, 0.5, JournalOptions::default()).await;

    two.first.expect_err("cut");
    let point = two.point.expect("a position");
    assert_eq!(point.consumed, point.at, "copy: packed offset = unpacked");
    two.second.expect("finished");
    assert_eq!(tree(&two.dest), expect(&files));
    assert!(leftovers(&two.dest).is_empty());
    assert!(two.second_start.unwrap() >= PACK_START + point.consumed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_saved_file_makes_the_folder_start_again_and_still_comes_out_right() {
    let files = vec![("a/b.bin".to_string(), mixed(3, 5_000_000))];
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let src = Cut::new(bytes.clone(), Some((pack_len(&bytes) as f64 * 0.6) as u64));
    run(
        src.clone(),
        &dest,
        cfg(),
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect_err("cut");
    let point = saved(&dest).expect("a position");
    assert!(
        point.len > 0,
        "the point should be inside the file: {point:?}"
    );

    // One byte inside the saved part changes.
    let part = dest.join("a/b.bin.zspart");
    let mut data = std::fs::read(&part).unwrap();
    let at = usize::try_from(point.len / 2).unwrap();
    data[at] ^= 0xFF;
    std::fs::write(&part, data).unwrap();

    src.mend();
    run(
        src.clone(),
        &dest,
        cfg(),
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect("the second run still finishes");
    assert_eq!(tree(&dest), expect(&files));
    assert_eq!(
        src.first_window(),
        Some(PACK_START),
        "the whole folder is fetched again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_block_has_no_restart_point_and_starts_again() {
    let files = vec![("one.bin".to_string(), mixed(4, 4_000_000))];
    let bytes = sevenz(&items(&files), 0, lzma2());
    let two = cut_and_finish(bytes, 0.6, JournalOptions::default()).await;
    two.first.expect_err("cut");
    assert!(two.point.is_none(), "{:?}", two.point);
    two.second.expect("finished");
    assert_eq!(tree(&two.dest), expect(&files));
    assert_eq!(two.second_start, Some(PACK_START));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_ignores_a_saved_position() {
    let files = vec![("big.bin".to_string(), mixed(6, 5_000_000))];
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    let two = cut_and_finish(
        bytes,
        0.6,
        JournalOptions {
            restart: true,
            ..JournalOptions::default()
        },
    )
    .await;
    two.first.expect_err("cut");
    assert!(two.point.is_some());
    two.second.expect("finished");
    assert_eq!(tree(&two.dest), expect(&files));
    assert_eq!(two.second_start, Some(PACK_START));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_folder_is_left_to_the_usual_path() {
    let files = vec![("tiny.bin".to_string(), mixed(7, 20_000))];
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let src = Cut::new(bytes, None);
    let mut c = cfg();
    c.checkpoint_min = 1024 * 1024;
    run(
        src,
        &dest,
        c,
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .unwrap();
    assert_eq!(tree(&dest), expect(&files));
    assert!(leftovers(&dest).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_big_folders_each_continue_from_their_own_place() {
    let files: Vec<(String, Vec<u8>)> = (0..3u64)
        .map(|i| (format!("part{i}.bin"), mixed(30 + i, 2_000_000)))
        .collect();
    let bytes = sevenz(&items(&files), 1, lzma2_blocks());
    let two = cut_and_finish(bytes, 0.7, JournalOptions::default()).await;
    two.first.expect_err("cut");
    two.second.expect("finished");
    assert_eq!(tree(&two.dest), expect(&files));
    assert!(leftovers(&two.dest).is_empty());
    assert_eq!(two.resumed + two.fetched, two.planned);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn positions_at_the_start_of_a_file_work() {
    // Files of exactly three blocks: restart points fall on the files' edges.
    let files: Vec<(String, Vec<u8>)> = (0..6u64)
        .map(|i| (format!("e{i}.bin"), mixed(40 + i, 3 * 256 * 1024)))
        .collect();
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    for cut in [0.35, 0.5, 0.65, 0.8] {
        let two = cut_and_finish(bytes.clone(), cut, JournalOptions::default()).await;
        two.first.expect_err("cut");
        two.second.expect("finished");
        assert_eq!(tree(&two.dest), expect(&files), "cut at {cut}");
        assert!(leftovers(&two.dest).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_position_inside_a_file_that_a_later_run_finished_is_still_usable() {
    let files: Vec<(String, Vec<u8>)> = (0..6u64)
        .map(|i| (format!("s{i}.bin"), mixed(50 + i, 900_000)))
        .collect();
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let pack = pack_len(&bytes);
    let src = Cut::new(bytes, Some(pack * 3 / 10));
    run(
        src.clone(),
        &dest,
        cfg(),
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect_err("first cut");
    let first = saved(&dest).expect("a position");

    // The second run gets further but saves nothing new, then is cut too.
    src.mend();
    let served = src.served.load(Ordering::SeqCst);
    // Most of what is left, so that several files are finished whatever the scheduling.
    let left = pack - first.consumed;
    *src.budget.lock().unwrap() = Some(served + left * 85 / 100);
    let mut quiet = cfg();
    quiet.checkpoint_every = u64::MAX / 2;
    run(
        src.clone(),
        &dest,
        quiet,
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect_err("second cut");
    assert_eq!(saved(&dest), Some(first.clone()), "nothing new was saved");
    assert!(
        tree(&dest)
            .keys()
            .filter(|n| !n.ends_with(".zspart"))
            .count()
            >= 2,
        "the second run finished some files"
    );

    // The third one starts from the old position, inside a file that is done by now.
    src.mend();
    run(
        src.clone(),
        &dest,
        cfg(),
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect("third run finishes");
    assert_eq!(tree(&dest), expect(&files));
    assert!(leftovers(&dest).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_named_like_a_working_file_does_not_stop_the_run() {
    // `big.bin.zspart` is a folder of the archive, so the big file cannot use that name while
    // it is written: it is written straight to its own name instead.
    let files = vec![("big.bin".to_string(), mixed(11, 3_000_000))];
    let mut all = items(&files);
    all.push(Item::Dir("big.bin.zspart"));
    let bytes = sevenz(&all, 0, lzma2_blocks());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    run(
        Cut::new(bytes, None),
        &dest,
        cfg(),
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect("extracts");
    assert_eq!(
        std::fs::read(dest.join("big.bin")).unwrap(),
        files[0].1,
        "the file is right"
    );
    assert!(dest.join("big.bin.zspart").is_dir());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_working_file_left_by_a_run_that_could_continue_is_removed_when_a_later_run_cannot() {
    let files = vec![("big.bin".to_string(), mixed(12, 5_000_000))];
    let bytes = sevenz(&items(&files), 0, lzma2_blocks());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("out");
    let budget = (pack_len(&bytes) as f64 * 0.6) as u64;
    let src = Cut::new(bytes, Some(budget));
    run(
        src.clone(),
        &dest,
        cfg(),
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect_err("cut");
    assert!(saved(&dest).is_some());
    assert_eq!(leftovers(&dest), vec!["big.bin.zspart".to_string()]);

    // A later run that treats the folder as too small to continue writes the real file.
    src.mend();
    let later = Config {
        checkpoint_min: 1 << 40,
        ..cfg()
    };
    run(
        src.clone(),
        &dest,
        later,
        JournalOptions::default(),
        Arc::new(Events::default()),
    )
    .await
    .expect("finishes");
    assert_eq!(tree(&dest), expect(&files));
    assert!(leftovers(&dest).is_empty(), "{:?}", leftovers(&dest));
}

/// Folder 0 finishes (with saved positions), folder 1 is cut, then a second run.
async fn two_runs(names: [&str; 3], user: Option<&str>) {
    let files: Vec<(String, Vec<u8>)> = vec![
        (names[0].into(), pseudo_random(1, 1 << 20)),
        (names[1].into(), pseudo_random(2, 3000)),
        (names[2].into(), pseudo_random(3, 3000)),
        ("big2.bin".into(), pseudo_random(4, 2 << 20)),
        ("b".into(), pseudo_random(5, 10)),
        ("c".into(), pseudo_random(6, 10)),
    ];
    let items: Vec<Item> = files
        .iter()
        .map(|(n, d)| Item::File(n, d.clone()))
        .collect();
    let zip = sevenz(&items, 3, copy());
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let mut c = cfg();
    c.unit_concurrency = 1;
    c.connections = 1;
    let src = Cut::new(zip, Some(2 << 20));
    let r = run(
        src.clone(),
        &dest,
        c.clone(),
        JournalOptions::default(),
        Arc::default(),
    )
    .await;
    assert!(r.is_err(), "{r:?}");
    assert!(saved(&dest).is_some(), "folder 0 saved a position");
    // The user puts a file of their own there between the two runs.
    if let Some(u) = user {
        std::fs::write(dest.join(u), b"the user's own file").unwrap();
    }
    src.mend();
    run(src, &dest, c, JournalOptions::default(), Arc::default())
        .await
        .unwrap();
    let mut want = expect(&files);
    if let Some(u) = user {
        want.insert(u.into(), b"the user's own file".to_vec());
    }
    let got = tree(&dest);
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        want.keys().collect::<Vec<_>>()
    );
    assert!(got == want);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_extracted_file_named_like_a_working_file_survives() {
    two_runs(["data.bin", "data.bin.zspart", "n"], None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_users_file_named_like_a_working_file_survives() {
    two_runs(["data.bin", "m", "n"], Some("n.zspart")).await;
}
