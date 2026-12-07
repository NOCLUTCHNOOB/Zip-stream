//! The real `zipstream` binary on archives that are already on disk.

use std::path::Path;
use std::process::Output;

use assert_cmd::Command;
use zs_testkit::fixtures::{compressible, gzip, tar_gz, zip_deflate, TarItem};
use zs_testkit::sevenz::{lzma2, sevenz, Item};

fn run(args: &[&str], cwd: &Path) -> Output {
    Command::cargo_bin("zipstream")
        .unwrap()
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn extract_and_probe_take_a_file_name() {
    let d = tempfile::tempdir().unwrap();
    let data = compressible(1, 100_000);
    std::fs::write(
        d.path().join("a.zip"),
        zip_deflate(&[("x.txt", data.clone())]),
    )
    .unwrap();

    let o = run(&["probe", "a.zip"], d.path());
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    for line in ["file: a.zip", "container: zip", "entries: 1"] {
        assert!(out(&o).contains(line), "{}", out(&o));
    }
    assert!(!out(&o).contains("requests"));

    let o = run(&["extract", "a.zip", "out"], d.path());
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    assert!(out(&o).contains("extracted 1 files"), "{}", out(&o));
    assert_eq!(std::fs::read(d.path().join("out/x.txt")).unwrap(), data);

    let o = run(&["extract", "nope.zip", "out2"], d.path());
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("no such file"), "{}", err(&o));
    assert!(!d.path().join("out2").exists());
}

#[test]
fn a_folder_extracts_every_archive_and_carries_on_past_a_bad_one() {
    let d = tempfile::tempdir().unwrap();
    let in_ = d.path().join("in");
    std::fs::create_dir(&in_).unwrap();
    let data = compressible(2, 50_000);
    std::fs::write(in_.join("one.zip"), zip_deflate(&[("f", data.clone())])).unwrap();
    std::fs::write(
        in_.join("two.tar.gz"),
        tar_gz(&[TarItem::File("g", data.clone())]),
    )
    .unwrap();
    std::fs::write(in_.join("three.txt.gz"), gzip(&data)).unwrap();
    std::fs::write(in_.join("broken.zip"), b"PK\x03\x04 not really").unwrap();
    // A zip by content but not by name: left alone.
    std::fs::write(in_.join("doc.docx"), zip_deflate(&[("h", data.clone())])).unwrap();

    let o = run(&["extract", "in", "out"], d.path());
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert!(
        out(&o).contains("archives: 3 extracted, 0 skipped, 1 failed"),
        "{}",
        out(&o)
    );
    assert!(err(&o).contains("broken.zip"), "{}", err(&o));
    for f in ["out/one/f", "out/two/g", "out/three.txt/three.txt"] {
        assert_eq!(std::fs::read(d.path().join(f)).unwrap(), data, "{f}");
    }
    assert!(!d.path().join("out/doc").exists());

    // Running again leaves filled folders alone and says so; --restart redoes them.
    std::fs::remove_file(in_.join("broken.zip")).unwrap();
    let o = run(&["extract", "in", "out"], d.path());
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(
        out(&o).contains("archives: 0 extracted, 3 skipped, 0 failed"),
        "{}",
        out(&o)
    );
    let o = run(&["extract", "in", "out", "--restart"], d.path());
    assert!(
        out(&o).contains("archives: 3 extracted, 0 skipped, 0 failed"),
        "{}{}",
        out(&o),
        err(&o)
    );
}

/// A folder may hold a half-extracted 7z (it has no resume journal) or another archive's files
/// (names shift when archives are added). Neither may be reported as success.
#[test]
fn a_folder_that_already_has_files_is_never_reported_as_done() {
    let d = tempfile::tempdir().unwrap();
    let in_ = d.path().join("in");
    std::fs::create_dir(&in_).unwrap();
    let items = [Item::File("a", compressible(3, 1000))];
    std::fs::write(in_.join("x.7z"), sevenz(&items, 1, lzma2())).unwrap();
    std::fs::create_dir_all(d.path().join("out/x")).unwrap();
    std::fs::write(d.path().join("out/x/half"), b"left over").unwrap();

    let o = run(&["extract", "in", "out"], d.path());
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    assert!(out(&o).contains("not extracted"), "{}", out(&o));
    assert!(err(&o).contains("1 of 1 archives"), "{}", err(&o));
    assert!(!d.path().join("out/x/a").exists());
}

#[test]
fn an_empty_folder_is_an_error() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("in")).unwrap();
    let o = run(&["extract", "in", "out"], d.path());
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("no archives found"), "{}", err(&o));
}
