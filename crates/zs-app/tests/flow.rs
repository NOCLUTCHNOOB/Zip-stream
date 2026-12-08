//! The whole flow the window performs: look, then run.

use std::path::Path;
use std::sync::Arc;

use zs_app::{look, run, Action, CancellationToken, Job, Kind, Progress};
use zs_testkit::fixtures::{compressible, tar_gz, zip_deflate, TarItem};
use zs_testkit::{Behavior, TestServer};

fn job(input: &str, action: Action, dest: &str) -> Job {
    Job {
        input: input.into(),
        action,
        dest: dest.into(),
        replace: false,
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
