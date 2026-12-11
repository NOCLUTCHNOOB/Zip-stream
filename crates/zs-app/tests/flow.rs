//! The whole flow the window performs: look, then run.

use std::path::Path;
use std::sync::Arc;

use zs_app::{look, run, run_tracked, Action, CancellationToken, Job, Kind, Progress, Saved};
use zs_testkit::fixtures::{compressible, pseudo_random, tar_gz, zip_deflate, zip_stored, TarItem};
use zs_testkit::{Behavior, TestServer};

/// Writes straight to stderr: the test harness captures `eprintln!` and would lose it when
/// the process is aborted.
macro_rules! say {
    ($($t:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}

fn job(input: &str, action: Action, dest: &str) -> Job {
    Job {
        input: input.into(),
        action,
        dest: dest.into(),
        replace: false,
        resume: false,
        extra_space: None,
        connections: None,
        max_rate: None,
        password: None,
    }
}

async fn go(j: Job) -> Result<zs_app::Done, zs_app::Failure> {
    run(j, CancellationToken::new(), Arc::new(Progress::default())).await
}

async fn see(input: &str, downloads: &Path) -> Result<zs_app::Found, zs_app::Failure> {
    look(input, downloads, CancellationToken::new()).await
}

#[tokio::test]
async fn a_link_to_a_zip_can_be_extracted_or_downloaded() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let data = compressible(1, 100_000);
    let zip = zip_deflate(&[("a.txt", data.clone()), ("b/c.txt", data.clone())]);
    let server = TestServer::start().await;
    server.add_file("/My%20Files.zip", zip.clone(), Behavior::default());
    let url = server.url("/My%20Files.zip");
    let d = tempfile::tempdir().unwrap();

    let found = see(&url, d.path()).await.unwrap();
    assert_eq!(found.kind, Kind::Link);
    assert_eq!(found.name, "My Files.zip");
    assert_eq!(found.format, "Zip archive");
    assert_eq!(found.files, Some(2));
    assert_eq!(found.actions, [Action::Extract, Action::Download]);
    assert!(found.extract_to.ends_with("My Files"));

    let progress = Arc::new(Progress::default());
    let done = run(
        job(&url, Action::Extract, &found.extract_to),
        CancellationToken::new(),
        progress.clone(),
    )
    .await
    .unwrap();
    assert_eq!(done.headline, "Extracted 2 files");
    assert_eq!(std::fs::read(done.folder.join("b/c.txt")).unwrap(), data);
    assert_eq!(progress.snapshot().files_done, 2);

    // Looking again offers a different folder, so nothing is in the way.
    let again = see(&url, d.path()).await.unwrap();
    assert!(again.extract_to.ends_with("My Files (2)"));

    go(job(&url, Action::Download, &found.download_to))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&found.download_to).unwrap(), zip);
}

#[tokio::test]
async fn a_plain_file_link_only_offers_download() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let server = TestServer::start().await;
    server.add_file("/setup.bin", vec![7; 4000], Behavior::default());
    let d = tempfile::tempdir().unwrap();
    let found = see(&server.url("/setup.bin"), d.path()).await.unwrap();
    assert_eq!(found.actions, [Action::Download]);
    assert_eq!(found.note, None);
    let missing = see(&server.url("/nothing"), d.path()).await.unwrap_err();
    assert!(missing.message.contains("no file"), "{missing:?}");
}

#[tokio::test]
async fn local_files_folders_and_what_goes_wrong() {
    let d = tempfile::tempdir().unwrap();
    let data = compressible(2, 20_000);
    let zip = d.path().join("one.zip");
    std::fs::write(&zip, zip_deflate(&[("f.txt", data.clone())])).unwrap();
    std::fs::write(
        d.path().join("two.tar.gz"),
        tar_gz(&[TarItem::File("g", data.clone())]),
    )
    .unwrap();

    // A path copied from Windows comes with quotes.
    let quoted = format!("\"{}\"", zip.display());
    let found = see(&quoted, d.path()).await.unwrap();
    assert_eq!((found.kind, found.files), (Kind::File, Some(1)));
    assert_eq!(found.actions, [Action::Extract]);

    // Something already there: said plainly, left alone, and "replace" gets past it.
    let out = d.path().join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("f.txt"), b"mine").unwrap();
    let dest = out.to_string_lossy().into_owned();
    let e = go(job(&quoted, Action::Extract, &dest)).await.unwrap_err();
    assert!(e.message.contains("is already there"), "{e:?}");
    assert_eq!(std::fs::read(out.join("f.txt")).unwrap(), b"mine");
    let mut replace = job(&quoted, Action::Extract, &dest);
    replace.replace = true;
    go(replace).await.unwrap();
    assert_eq!(std::fs::read(out.join("f.txt")).unwrap(), data);

    let folder = d.path().to_string_lossy().into_owned();
    let found = see(&folder, d.path()).await.unwrap();
    assert_eq!(found.kind, Kind::Folder);
    assert_eq!(found.archives, ["one.zip", "two.tar.gz"]);
    let done = go(job(&folder, Action::Extract, &found.extract_to))
        .await
        .unwrap();
    assert!(done.complete, "{done:?}");
    assert_eq!(done.headline, "Extracted 2 archives");
    // Again: the folders are filled now, which is not success.
    let done = go(job(&folder, Action::Extract, &found.extract_to))
        .await
        .unwrap();
    assert!(!done.complete);
    assert_eq!(done.headline, "Extracted 0 of 2 archives");
    assert_eq!(done.notes.len(), 2);

    let e = go(job(&quoted, Action::Extract, "relative/path"))
        .await
        .unwrap_err();
    assert!(e.message.contains("full folder path"), "{e:?}");
    assert!(see("nope.zip", d.path()).await.is_err());

    let cancel = CancellationToken::new();
    cancel.cancel();
    let stopped = run(
        job(
            &quoted,
            Action::Extract,
            &d.path().join("c").to_string_lossy(),
        ),
        cancel,
        Arc::new(Progress::default()),
    )
    .await
    .unwrap_err();
    assert!(stopped.stopped, "{stopped:?}");
}

#[test]
fn the_window_can_run_these_on_any_thread() {
    fn send<T: Send>(_: T) {}
    let downloads = std::path::PathBuf::from("x");
    send(look("x", &downloads, CancellationToken::new()));
    send(run(
        job("x", Action::Extract, "/x"),
        CancellationToken::new(),
        Arc::new(Progress::default()),
    ));
}

/// Waits until `ready` holds for the run's progress.
async fn until(progress: &Progress, ready: impl Fn(&zs_app::Snapshot) -> bool) {
    for _ in 0..1000 {
        if ready(&progress.snapshot()) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    say!("until: gave up at {:?}", progress.snapshot());
    panic!("{:?}", progress.snapshot());
}

fn slow() -> Behavior {
    Behavior {
        etag: Some("\"v1\"".into()),
        global_bps: Some(40_000_000),
        ..Behavior::default()
    }
}

fn dead() -> Behavior {
    Behavior {
        fail_first: Some((u32::MAX, 403)),
        ..Behavior::default()
    }
}

/// Much bigger than what is in flight at once (8 connections of 4 MiB), so that a pause or
/// a dead link lands in the middle of the work.
fn big_zip() -> (Vec<u8>, Vec<(&'static str, Vec<u8>)>) {
    const NAMES: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    let files: Vec<(&str, Vec<u8>)> = NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| (*n, pseudo_random(i as u64, 9_000_000)))
        .collect();
    (zip_stored(&files), files)
}

fn assert_files(dir: &Path, files: &[(&str, Vec<u8>)]) {
    for (name, data) in files {
        assert!(&std::fs::read(dir.join(name)).unwrap() == data, "{name}");
    }
}

#[tokio::test]
async fn pause_then_replace_an_expired_link_mid_file() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let (zip, files) = big_zip();
    let server = TestServer::start().await;
    server.add_file("/a.zip", zip.clone(), slow());
    let d = tempfile::tempdir().unwrap();
    for action in [Action::Extract, Action::Download] {
        server.add_file("/a.zip", zip.clone(), slow());
        server.add_file("/fresh", zip.clone(), slow());
        let dest = d.path().join(format!("{action:?}"));
        let url = server.url("/a.zip");
        let saved = Saved::new(d.path().join("list.json"));
        let progress = Arc::new(Progress::default());
        let task = tokio::spawn({
            let j = job(&url, action, &dest.to_string_lossy());
            let (progress, saved) = (progress.clone(), saved.clone());
            async move { run_tracked(j, CancellationToken::new(), progress, &saved).await }
        });
        until(&progress, |s| s.done_bytes > 4_000_000 && s.can_pause).await;
        progress.pause();
        assert_eq!(progress.snapshot().state, "paused");
        server.add_file("/a.zip", zip.clone(), dead());
        progress.resume();
        until(&progress, |s| s.state == "expired").await;
        assert!(!task.is_finished());
        let fresh = server.url("/fresh");
        progress.new_link(&fresh).await.unwrap();
        assert_eq!(saved.list()[0].input, fresh, "remembered for next time");
        task.await.unwrap().unwrap();
        match action {
            Action::Extract => assert_files(&dest, &files),
            Action::Download => assert!(std::fs::read(&dest).unwrap() == zip),
        }
        assert!(saved.list().is_empty(), "finished: nothing to remember");
    }
}

#[tokio::test]
async fn stopped_runs_are_remembered_and_continue_with_a_new_link() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let (zip, files) = big_zip();
    let server = TestServer::start().await;
    let d = tempfile::tempdir().unwrap();
    for action in [Action::Extract, Action::Download] {
        server.add_file("/a.zip", zip.clone(), slow());
        server.add_file("/fresh", zip.clone(), slow());
        let dest = d.path().join(format!("{action:?}"));
        let dest_text = dest.to_string_lossy().into_owned();
        let url = server.url("/a.zip");
        let list = d.path().join("list.json");
        let saved = Saved::new(&list);
        let (progress, cancel) = (Arc::new(Progress::default()), CancellationToken::new());
        let task = tokio::spawn({
            let j = job(&url, action, &dest_text);
            let (progress, saved, cancel) = (progress.clone(), saved.clone(), cancel.clone());
            async move { run_tracked(j, cancel, progress, &saved).await }
        });
        // Far enough that part of it is finished and on disk.
        until(&progress, |s| s.done_bytes > 50_000_000).await;
        cancel.cancel();
        let stopped = task.await.unwrap().unwrap_err();
        assert!(stopped.stopped && stopped.can_resume, "{stopped:?}");

        // As after restarting the app.
        let saved = Saved::new(&list);
        assert_eq!(saved.list().len(), 1);
        assert_eq!(saved.list()[0].dest, dest_text);

        // The old link is dead by now: said so, and still remembered.
        server.add_file("/a.zip", zip.clone(), dead());
        let e = run_tracked(
            job(&url, action, &dest_text),
            CancellationToken::new(),
            Arc::new(Progress::default()),
            &saved,
        )
        .await
        .unwrap_err();
        assert!(e.message.contains("expired") && e.can_resume, "{e:?}");
        assert_eq!(saved.list()[0].input, url);

        let progress = Arc::new(Progress::default());
        let task = tokio::spawn({
            let j = job(&server.url("/fresh"), action, &dest_text);
            let (progress, saved) = (progress.clone(), saved.clone());
            async move { run_tracked(j, CancellationToken::new(), progress, &saved).await }
        });
        // The bar starts where it was left, not at zero.
        until(&progress, |s| s.done_bytes > 0).await;
        assert!(
            progress.snapshot().done_bytes > 8_000_000,
            "{:?}",
            progress.snapshot()
        );
        task.await.unwrap().unwrap();
        match action {
            Action::Extract => {
                assert_files(&dest, &files);
                let end = progress.snapshot();
                assert_eq!((end.files_done, end.files_total), (10, 10));
            }
            Action::Download => assert!(std::fs::read(&dest).unwrap() == zip),
        }
        assert!(saved.list().is_empty());
    }
}

struct Running {
    progress: Arc<Progress>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<Result<zs_app::Done, zs_app::Failure>>,
}

fn begin(j: Job, saved: &Saved) -> Running {
    let (progress, cancel) = (Arc::new(Progress::default()), CancellationToken::new());
    let task = tokio::spawn({
        let (progress, cancel, saved) = (progress.clone(), cancel.clone(), saved.clone());
        async move { run_tracked(j, cancel, progress, &saved).await }
    });
    Running {
        progress,
        cancel,
        task,
    }
}

fn resumed(mut j: Job) -> Job {
    j.resume = true;
    j
}

fn stamped(etag: Option<&str>) -> Behavior {
    Behavior {
        etag: etag.map(|e| format!("\"{e}\"")),
        ..slow()
    }
}

/// Same size and same beginning, different from there on.
fn imposter(zip: &[u8]) -> Vec<u8> {
    let mut other = zip.to_vec();
    for b in &mut other[2_000_000..] {
        *b = b.wrapping_add(1);
    }
    other
}

#[tokio::test]
async fn a_new_link_to_a_different_file_is_refused_even_without_stamps() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let (zip, _) = big_zip();
    let server = TestServer::start().await;
    let d = tempfile::tempdir().unwrap();
    for (n, (ours, theirs)) in [(None, None), (Some("v1"), Some("v2"))]
        .into_iter()
        .enumerate()
    {
        server.add_file("/a", zip.clone(), stamped(ours));
        server.add_file("/same", zip.clone(), stamped(theirs));
        server.add_file("/other", imposter(&zip), stamped(theirs));
        let dest = d
            .path()
            .join(format!("f{n}"))
            .to_string_lossy()
            .into_owned();
        let saved = Saved::new(d.path().join(format!("{n}.json")));
        let start = job(&server.url("/a"), Action::Download, &dest);

        // While paused.
        let run = begin(start.clone(), &saved);
        until(&run.progress, |s| s.done_bytes > 40_000_000).await;
        run.progress.pause();
        let e = run
            .progress
            .new_link(&server.url("/other"))
            .await
            .unwrap_err();
        assert!(e.message.contains("different file"), "{n}: {e:?}");
        assert_eq!(run.progress.snapshot().state, "paused");
        run.cancel.cancel();
        run.task.await.unwrap().unwrap_err();

        // After closing the app.
        let wrong = resumed(job(&server.url("/other"), Action::Download, &dest));
        let e = begin(wrong, &saved).task.await.unwrap().unwrap_err();
        assert!(e.message.contains("different file"), "{n}: {e:?}");
        assert!(e.can_resume);
        assert_eq!(saved.list()[0].input, server.url("/a"), "{n}");

        let right = resumed(job(&server.url("/same"), Action::Download, &dest));
        begin(right, &saved).task.await.unwrap().unwrap();
        assert!(std::fs::read(&dest).unwrap() == zip, "{n}");
    }
}

#[tokio::test]
async fn a_mirror_link_can_still_be_resumed_after_closing() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let (zip, files) = big_zip();
    let server = TestServer::start().await;
    let d = tempfile::tempdir().unwrap();
    for action in [Action::Extract, Action::Download] {
        server.add_file("/a", zip.clone(), stamped(Some("v1")));
        server.add_file("/mirror", zip.clone(), stamped(Some("m9")));
        let dest = d.path().join(format!("{action:?}"));
        let text = dest.to_string_lossy().into_owned();
        let saved = Saved::new(d.path().join("list.json"));
        let run = begin(job(&server.url("/a"), action, &text), &saved);
        until(&run.progress, |s| s.done_bytes > 30_000_000).await;
        run.progress.pause();
        run.progress.new_link(&server.url("/mirror")).await.unwrap();
        until(&run.progress, |s| s.done_bytes > 45_000_000).await;
        run.cancel.cancel();
        run.task.await.unwrap().unwrap_err();

        let again = resumed(job(&server.url("/mirror"), action, &text));
        begin(again, &saved).task.await.unwrap().unwrap();
        match action {
            Action::Extract => assert_files(&dest, &files),
            Action::Download => assert!(std::fs::read(&dest).unwrap() == zip),
        }
    }
}

#[tokio::test]
async fn a_replacing_run_can_be_resumed_without_starting_over() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let (zip, files) = big_zip();
    let server = TestServer::start().await;
    server.add_file("/a", zip.clone(), slow());
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("out");
    std::fs::create_dir(&dest).unwrap();
    for (name, _) in &files {
        std::fs::write(dest.join(name), b"an older copy").unwrap();
    }
    let saved = Saved::new(d.path().join("list.json"));
    let mut start = job(&server.url("/a"), Action::Extract, &dest.to_string_lossy());
    start.replace = true;
    let run = begin(start.clone(), &saved);
    until(&run.progress, |s| s.done_bytes > 50_000_000).await;
    run.cancel.cancel();
    run.task.await.unwrap().unwrap_err();
    assert!(saved.list()[0].replace);

    let run = begin(resumed(start), &saved);
    until(&run.progress, |s| s.done_bytes > 0).await;
    assert!(run.progress.snapshot().done_bytes > 8_000_000, "kept");
    run.task.await.unwrap().unwrap();
    assert_files(&dest, &files);
}

#[tokio::test]
async fn resuming_a_download_never_takes_over_your_file() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let (zip, _) = big_zip();
    let server = TestServer::start().await;
    server.add_file("/a", zip.clone(), slow());
    let d = tempfile::tempdir().unwrap();
    let dest = d.path().join("a.zip");
    let saved = Saved::new(d.path().join("list.json"));
    let start = job(&server.url("/a"), Action::Download, &dest.to_string_lossy());
    let run = begin(start.clone(), &saved);
    until(&run.progress, |s| s.done_bytes > 40_000_000).await;
    run.cancel.cancel();
    run.task.await.unwrap().unwrap_err();

    std::fs::write(&dest, b"mine").unwrap();
    let e = begin(resumed(start.clone()), &saved)
        .task
        .await
        .unwrap()
        .unwrap_err();
    assert!(e.message.contains("already there") && e.can_resume, "{e:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"mine");

    std::fs::remove_file(&dest).unwrap();
    begin(resumed(start), &saved).task.await.unwrap().unwrap();
    assert!(std::fs::read(&dest).unwrap() == zip);
}

/// Ends the whole test process with a message if the test is still going after `secs`, so a
/// hang shows up in the logs (with what the test was doing) instead of stalling CI for hours.
struct Watchdog(
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::Mutex<String>>,
);

impl Watchdog {
    fn start(secs: u64, dest: std::path::PathBuf) -> Watchdog {
        use std::sync::atomic::Ordering;
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let phase = Arc::new(std::sync::Mutex::new(String::from("starting")));
        let (d, p) = (done.clone(), phase.clone());
        std::thread::spawn(move || {
            for _ in 0..secs * 10 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if d.load(Ordering::Relaxed) {
                    return;
                }
            }
            let phase = p.lock().map(|s| s.clone()).unwrap_or_default();
            say!("WATCHDOG: stuck for {secs}s in phase '{phase}'");
            let mut stack = vec![dest];
            while let Some(dir) = stack.pop() {
                for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let m = e.metadata().ok();
                    say!(
                        "WATCHDOG: {:?} {:?} bytes",
                        e.path(),
                        m.as_ref().map(|m| m.len())
                    );
                    if m.is_some_and(|m| m.is_dir()) {
                        stack.push(e.path());
                    }
                }
            }
            std::process::abort();
        });
        Watchdog(done, phase)
    }

    fn at(&self, what: &str) {
        if let Ok(mut p) = self.1.lock() {
            *p = what.to_string();
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[test]
fn a_stopped_big_file_inside_a_zip_continues_where_it_was() {
    // The runtime is built by hand so that waiting for it to shut down is watched too.
    let dir = tempfile::tempdir().unwrap();
    let dog = Watchdog::start(150, dir.path().to_path_buf());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    // Even a failing test must not wait for the runtime's threads to finish: they may be
    // stuck, and the test would then hang instead of reporting what failed.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(big_file_continues(&dog, dir.path()));
    }));
    dog.at("the test is done, waiting for the runtime to shut down");
    rt.shutdown_timeout(std::time::Duration::from_secs(30));
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// Waits until the half-written file in `dest` is `at_least` bytes: what was written, not
/// what was fetched (a slow machine can fetch far ahead of what is decoded).
async fn written(dest: &std::path::Path, name: &str, at_least: u64) {
    for _ in 0..3000 {
        let len = std::fs::metadata(dest.join(name)).map_or(0, |m| m.len());
        if len >= at_least {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }
    panic!("{name} never reached {at_least} bytes");
}

async fn big_file_continues(dog: &Watchdog, root: &std::path::Path) {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    dog.at("making the test data");
    let big = pseudo_random(77, 170_000_000);
    let zip = zip_stored(&[("disk.img", big.clone())]);
    let server = TestServer::start().await;
    server.add_file("/a.zip", zip.clone(), slow());
    let d = root;
    let dest = d.join("out");
    let dest_text = dest.to_string_lossy().into_owned();
    dog.at("first run, waiting for progress");
    let saved = Saved::new(d.join("list.json"));
    let first = begin(
        job(&server.url("/a.zip"), Action::Extract, &dest_text),
        &saved,
    );
    written(&dest, "disk.img.zspart", 40 * 1024 * 1024).await;
    dog.at("first run, stopping");
    first.cancel.cancel();
    let stopped = first.task.await.unwrap().unwrap_err();
    dog.at("first run stopped");
    assert!(stopped.stopped && stopped.can_resume, "{stopped:?}");
    // The window can say how much of the big file is saved.
    let said = stopped.kept.clone().expect("the stop says what was kept");
    assert_eq!(said.name, "disk.img");
    assert!(said.saved);
    assert!(said.bytes >= 16 * 1024 * 1024, "{said:?}");
    // Not there yet, and not pretending to be.
    assert!(!dest.join("disk.img").exists());
    let kept = std::fs::metadata(dest.join("disk.img.zspart"))
        .unwrap()
        .len();
    assert!(kept >= 40 * 1024 * 1024, "kept {kept}");

    // As after restarting the app: the bar starts where the file was left.
    let saved = Saved::new(d.join("list.json"));
    let second = begin(
        resumed(job(&server.url("/a.zip"), Action::Extract, &dest_text)),
        &saved,
    );
    dog.at("second run, waiting for progress");
    until(&second.progress, |s| s.done_bytes > 0).await;
    dog.at("second run, finishing");
    // From the saved position, not from the start of the file.
    assert!(
        second.progress.snapshot().done_bytes >= said.bytes,
        "{:?}",
        second.progress.snapshot()
    );
    second.task.await.unwrap().unwrap();
    dog.at("second run finished, checking the file");
    assert!(std::fs::read(dest.join("disk.img")).unwrap() == big);
    assert!(!dest.join("disk.img.zspart").exists());
    assert!(saved.list().is_empty());
}

#[tokio::test]
async fn a_link_is_named_after_what_the_server_says() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let zip = zip_deflate(&[("a.txt", compressible(1, 5_000))]);
    let server = TestServer::start().await;
    let named = |header: &str| Behavior {
        content_disposition: Some(header.to_string()),
        ..Behavior::default()
    };
    server.add_file(
        "/download/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        zip.clone(),
        named(r#"attachment; filename="Dirt-Town-Repack.zip""#),
    );
    server.add_file(
        "/evil",
        zip.clone(),
        named(r#"attachment; filename="..\..\Windows\a:b?.zip""#),
    );
    server.add_file(
        "/device",
        zip.clone(),
        named(r#"attachment; filename="CON.zip""#),
    );
    let d = tempfile::tempdir().unwrap();

    let url =
        server.url("/download/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
    let found = see(&url, d.path()).await.unwrap();
    assert_eq!(found.name, "Dirt-Town-Repack.zip");
    assert!(
        found.extract_to.ends_with("Dirt-Town-Repack"),
        "{}",
        found.extract_to
    );
    assert!(found.download_to.ends_with("Dirt-Town-Repack.zip"));

    // Folders and characters Windows refuses never reach the path.
    let found = see(&server.url("/evil"), d.path()).await.unwrap();
    assert_eq!(found.name, "a_b_.zip");
    assert!(Path::new(&found.download_to).starts_with(d.path()));

    // A reserved device name falls back to the link's own name.
    let found = see(&server.url("/device"), d.path()).await.unwrap();
    assert_eq!(found.name, "device");
}

#[tokio::test]
async fn a_speed_limit_slows_a_download() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    let data = pseudo_random(5, 600_000);
    let server = TestServer::start().await;
    server.add_file("/big.bin", data.clone(), Behavior::default());
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("big.bin");
    let mut j = job(
        &server.url("/big.bin"),
        Action::Download,
        &out.to_string_lossy(),
    );
    j.max_rate = Some(300_000);
    j.connections = Some(2);
    let t = std::time::Instant::now();
    go(j).await.unwrap();
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(1200),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(std::fs::read(&out).unwrap(), data);
}
