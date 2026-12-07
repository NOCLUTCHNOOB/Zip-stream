//! Archives on this computer, the way a front end uses the engine.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zs_engine::{
    open_file, CancellationToken, Connections, Container, DownloadRequest, Error, ExtractReport,
    ExtractRequest, ProgressEvent, ProgressSink, Result, Settings,
};
use zs_testkit::fixtures::{compressible, gzip, pseudo_random, tar_gz, zip_deflate, TarItem};
use zs_testkit::sevenz::{lzma2, sevenz, Item};

struct Quiet;
impl ProgressSink for Quiet {
    fn on_event(&self, _: ProgressEvent) {}
}

fn put(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, data).unwrap();
    p
}

async fn extract_with(
    archive: &Path,
    request: ExtractRequest,
    settings: &Settings,
) -> Result<ExtractReport> {
    open_file(archive, settings, CancellationToken::new())?
        .prepare_extract()
        .await?
        .run(request, Arc::new(Quiet))
        .await
}

async fn extract(archive: &Path, dest: &Path) -> Result<ExtractReport> {
    extract_with(archive, ExtractRequest::new(dest), &Settings::default()).await
}

#[tokio::test]
async fn zip_is_inspected_and_extracted_whatever_its_name() {
    let d = tempfile::tempdir().unwrap();
    let a = compressible(1, 300_000);
    let b = pseudo_random(2, 9_000_000); // larger than one 4 MiB block
    let zip = zip_deflate(&[("a.txt", a.clone()), ("sub/b.bin", b.clone())]);
    let path = put(d.path(), "no-extension", &zip);

    let found = open_file(&path, &Settings::default(), CancellationToken::new())
        .unwrap()
        .inspect()
        .await;
    assert!(found.local && found.requests == 0);
    assert_eq!(found.container, Container::Zip);
    assert_eq!(found.total_len, Some(zip.len() as u64));
    assert_eq!(found.zip.unwrap().unwrap().entries, 2);

    let out = d.path().join("out");
    let report = extract(&path, &out).await.unwrap();
    assert_eq!(report.files, 2);
    assert_eq!(std::fs::read(out.join("a.txt")).unwrap(), a);
    assert_eq!(std::fs::read(out.join("sub/b.bin")).unwrap(), b);
    assert!(!out.join(".zipstream").exists());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        zip,
        "the archive is untouched"
    );
}

#[tokio::test]
async fn seven_z_tar_gz_and_single_gz_extract() {
    let d = tempfile::tempdir().unwrap();
    let data = compressible(3, 500_000);

    let p = put(
        d.path(),
        "a.7z",
        &sevenz(&[Item::File("in/seven.txt", data.clone())], 1, lzma2()),
    );
    extract(&p, &d.path().join("7z")).await.unwrap();
    assert_eq!(
        std::fs::read(d.path().join("7z/in/seven.txt")).unwrap(),
        data
    );

    let p = put(
        d.path(),
        "a.tar.gz",
        &tar_gz(&[TarItem::File("in/tar.txt", data.clone())]),
    );
    extract(&p, &d.path().join("tar")).await.unwrap();
    assert_eq!(
        std::fs::read(d.path().join("tar/in/tar.txt")).unwrap(),
        data
    );

    let p = put(d.path(), "REPORT.CSV.GZ", &gzip(&data));
    extract(&p, &d.path().join("one")).await.unwrap();
    assert_eq!(
        std::fs::read(d.path().join("one/REPORT.CSV")).unwrap(),
        data
    );
}

/// The reads must not need the pool the decoders sit in: with one blocking thread more than
/// there are decoders this used to be able to hang.
#[test]
fn many_entries_do_not_starve_a_tiny_blocking_pool() {
    let d = tempfile::tempdir().unwrap();
    let files: Vec<(String, Vec<u8>)> = (0..40)
        .map(|i| (format!("f{i}"), pseudo_random(i, 600_000)))
        .collect();
    let refs: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, v)| (n.as_str(), v.clone())).collect();
    let path = put(d.path(), "m.zip", &zip_deflate(&refs));
    let out = d.path().join("out");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let settings = Settings {
        connections: Connections::Fixed(1),
        ..Settings::default()
    };
    let report = rt
        .block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                extract_with(&path, ExtractRequest::new(&out), &settings),
            )
            .await
        })
        .expect("extraction hung")
        .unwrap();
    assert_eq!(report.files, 40);
}

#[tokio::test]
async fn restarting_into_the_archives_own_folder_never_overwrites_it() {
    let d = tempfile::tempdir().unwrap();
    // The archive holds an entry with the archive's own name.
    let inner = b"not the archive".to_vec();
    let zip = zip_deflate(&[("self.zip", inner.clone())]);
    let tgz = tar_gz(&[TarItem::File("self.tar.gz", inner)]);
    for (name, bytes) in [("self.zip", zip), ("self.tar.gz", tgz)] {
        let path = put(d.path(), name, &bytes);
        for restart in [false, true] {
            let request = ExtractRequest {
                restart,
                ..ExtractRequest::new(d.path())
            };
            let r = extract_with(&path, request, &Settings::default()).await;
            assert!(r.is_err(), "{name} restart={restart}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name} was damaged");
        }
        let _ = std::fs::remove_dir_all(d.path().join(".zipstream"));
    }
}

#[tokio::test]
async fn a_resume_is_refused_when_the_archive_changed() {
    let d = tempfile::tempdir().unwrap();
    let data = compressible(4, 200_000);
    // Two tars of the same compressed size; cut the first short so its journal stays.
    let good = tar_gz(&[TarItem::File("x", data.clone())]);
    let path = put(d.path(), "a.tar.gz", &good[..good.len() - 4]);
    let out = d.path().join("out");
    assert!(extract(&path, &out).await.is_err());
    assert!(out.join(".zipstream").exists());

    std::thread::sleep(std::time::Duration::from_millis(50));
    std::fs::write(&path, &good[..good.len() - 4]).unwrap(); // same size, newer
    let e = extract(&path, &out).await.unwrap_err().to_string();
    assert!(e.contains("since-changed"), "{e}");
}

#[tokio::test]
async fn what_cannot_be_done_says_why() {
    let d = tempfile::tempdir().unwrap();
    let plain = put(d.path(), "notes.txt", b"hello");
    let e = extract(&plain, &d.path().join("o"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("not a supported archive") && !e.contains("get"),
        "{e}"
    );
    assert!(!d.path().join("o").exists());

    let empty = put(d.path(), "empty.zip", b"");
    assert!(extract(&empty, &d.path().join("o")).await.is_err());

    // Folders and missing files.
    for p in [d.path().to_path_buf(), d.path().join("missing.zip")] {
        assert!(open_file(&p, &Settings::default(), CancellationToken::new()).is_err());
    }

    let r = open_file(&plain, &Settings::default(), CancellationToken::new())
        .unwrap()
        .download(DownloadRequest::new(d.path().join("copy")), Arc::new(Quiet))
        .await;
    assert!(matches!(r, Err(Error::Unsupported(_))));
}

#[tokio::test]
async fn cancel_stops_every_kind() {
    let d = tempfile::tempdir().unwrap();
    let data = pseudo_random(5, 2_000_000);
    let cases = [
        ("a.zip", zip_deflate(&[("x", data.clone())])),
        ("a.7z", sevenz(&[Item::File("x", data.clone())], 1, lzma2())),
        ("a.tar.gz", tar_gz(&[TarItem::File("x", data.clone())])),
    ];
    for (name, bytes) in cases {
        let path = put(d.path(), name, &bytes);
        let cancel = CancellationToken::new();
        let job = open_file(&path, &Settings::default(), cancel.clone())
            .unwrap()
            .prepare_extract()
            .await
            .unwrap();
        cancel.cancel();
        let out = d.path().join(format!("out-{name}"));
        let r = job.run(ExtractRequest::new(&out), Arc::new(Quiet)).await;
        assert!(matches!(r, Err(Error::Cancelled)), "{name}: {r:?}");
        assert!(!out.join("x").exists(), "{name} left a partial file");
    }
}

/// Both formats with a journal: the first entry is new, the second meets a file of the user's.
fn two_entry_archives() -> [(&'static str, Vec<u8>); 2] {
    let first = compressible(6, 3000);
    let second = b"from the archive".to_vec();
    [
        (
            "a.zip",
            zip_deflate(&[("new.txt", first.clone()), ("keep.txt", second.clone())]),
        ),
        (
            "a.tar.gz",
            tar_gz(&[
                TarItem::File("new.txt", first),
                TarItem::File("keep.txt", second),
            ]),
        ),
    ]
}

#[tokio::test]
async fn running_again_never_overwrites_a_file_the_user_already_had() {
    for (name, bytes) in two_entry_archives() {
        let d = tempfile::tempdir().unwrap();
        let path = put(d.path(), name, &bytes);
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let mine = put(&out, "keep.txt", b"mine");
        for run in 1..=3 {
            let e = extract(&path, &out).await.unwrap_err().to_string();
            assert!(
                e.contains("keep.txt already exists"),
                "{name} run {run}: {e}"
            );
            assert_eq!(std::fs::read(&mine).unwrap(), b"mine", "{name} run {run}");
        }
        // Once the file is out of the way the run completes, reusing what it had written.
        std::fs::remove_file(&mine).unwrap();
        extract(&path, &out).await.unwrap();
        assert_eq!(std::fs::read(&mine).unwrap(), b"from the archive", "{name}");
        assert!(!out.join(".zipstream").exists(), "{name}");
    }
}

#[tokio::test]
async fn a_resume_still_overwrites_what_the_earlier_run_created() {
    for (name, bytes) in two_entry_archives() {
        let d = tempfile::tempdir().unwrap();
        let path = put(d.path(), name, &bytes);
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let mine = put(&out, "keep.txt", b"mine");
        assert!(extract(&path, &out).await.is_err());
        // As if the run had been killed while writing: our file is there but incomplete.
        put(&out, "new.txt", b"half");
        std::fs::remove_file(&mine).unwrap();
        extract(&path, &out).await.unwrap();
        assert_eq!(
            std::fs::read(out.join("new.txt")).unwrap(),
            compressible(6, 3000),
            "{name}"
        );
    }
}

#[tokio::test]
async fn restart_is_the_explicit_way_to_overwrite() {
    for (name, bytes) in two_entry_archives() {
        let d = tempfile::tempdir().unwrap();
        let path = put(d.path(), name, &bytes);
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let mine = put(&out, "keep.txt", b"mine");
        let request = ExtractRequest {
            restart: true,
            ..ExtractRequest::new(&out)
        };
        extract_with(&path, request, &Settings::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&mine).unwrap(), b"from the archive", "{name}");
    }
}

#[cfg(feature = "rar")]
#[tokio::test]
async fn rar_extracts_from_a_file() {
    let d = tempfile::tempdir().unwrap();
    for name in ["rar4_stored.rar", "rar5_tree.rar"] {
        let archive = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures")
            .join(name);
        let report = extract(&archive, &d.path().join(name)).await.unwrap();
        assert!(report.files > 0, "{name}");
    }
}

#[tokio::test]
async fn a_resume_leaves_files_that_appeared_after_the_failed_run() {
    // An empty entry, then one whose data does not match its checksum.
    let mut zip = zip_deflate(&[
        ("settings.ini", Vec::new()),
        ("report.txt", b"archive data".to_vec()),
    ]);
    let central = zip.windows(4).rposition(|w| w == b"PK\x01\x02").unwrap();
    zip[central + 16] ^= 0xff; // CRC of the last entry
    let d = tempfile::tempdir().unwrap();
    let path = put(d.path(), "bad.zip", &zip);
    let out = d.path().join("out");
    assert!(extract(&path, &out).await.is_err());
    assert!(!out.join("report.txt").exists());

    let report = put(&out, "report.txt", b"my own good copy");
    let settings = put(&out, "settings.ini", b"user=me");
    assert!(extract(&path, &out).await.is_err());
    assert_eq!(std::fs::read(&report).unwrap(), b"my own good copy");
    assert_eq!(std::fs::read(&settings).unwrap(), b"user=me");
}
