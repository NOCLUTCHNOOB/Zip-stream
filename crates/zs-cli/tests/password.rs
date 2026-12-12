//! The real `zipstream` binary on a protected zip (made by Info-ZIP and 7-Zip, see
//! `crates/zs-zip/tests/data/README.md`).

use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;

fn archive(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../zs-zip/tests/data")
        .join(name)
}

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut c = Command::cargo_bin("zipstream").unwrap();
    // The variable may be set on the machine running the tests.
    c.env_remove("ZS_PASSWORD");
    for (k, v) in envs {
        c.env(k, v);
    }
    c.args(args).output().unwrap()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn the_password_comes_from_a_flag_or_the_environment() {
    for (name, how) in [("zipcrypto.zip", "flag"), ("aes256.zip", "env")] {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("out");
        let zip = archive(name);
        let (zip, dest_s) = (zip.to_string_lossy(), dest.to_string_lossy());
        let o = if how == "flag" {
            run(&["extract", &zip, &dest_s, "--password", "secret"], &[])
        } else {
            run(&["extract", &zip, &dest_s], &[("ZS_PASSWORD", "secret")])
        };
        assert_eq!(o.status.code(), Some(0), "{name}: {}", err(&o));
        assert_eq!(
            std::fs::read(dest.join("hello.txt")).unwrap(),
            b"hello, protected world\n",
            "{name}"
        );
    }
}

#[test]
fn a_missing_or_wrong_password_fails_clearly_and_writes_nothing() {
    for (pass, want) in [
        (None, "password is needed"),
        (Some("nope"), "wrong password"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("out");
        let zip = archive("aes256.zip");
        let (zip, dest_s) = (zip.to_string_lossy(), dest.to_string_lossy());
        let o = match pass {
            None => run(&["extract", &zip, &dest_s], &[]),
            Some(p) => run(&["extract", &zip, &dest_s, "--password", p], &[]),
        };
        assert_ne!(o.status.code(), Some(0));
        assert!(err(&o).contains(want), "{}", err(&o));
        assert!(
            !dest.join("hello.txt").exists(),
            "wrote a file before checking the password"
        );
    }
}

#[test]
fn a_protected_7z_takes_the_same_flag_and_fails_the_same_way() {
    use zs_testkit::sevenz::{sevenz_encrypted, Item};
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("p.7z");
    let items = [Item::File("hello.txt", b"hello, 7z world\n".to_vec())];
    std::fs::write(&file, sevenz_encrypted(&items, "secret", true)).unwrap();
    let f = file.to_string_lossy();

    for (pass, want) in [
        (None, "password is needed"),
        (Some("nope"), "wrong password"),
    ] {
        let dest = d.path().join(format!("out-{pass:?}"));
        let dest_s = dest.to_string_lossy();
        let o = match pass {
            None => run(&["extract", &f, &dest_s], &[]),
            Some(p) => run(&["extract", &f, &dest_s, "--password", p], &[]),
        };
        assert_ne!(o.status.code(), Some(0));
        assert!(err(&o).contains(want), "{}", err(&o));
        assert!(!dest.join("hello.txt").exists());
    }
    let dest = d.path().join("ok");
    let o = run(
        &[
            "extract",
            &f,
            &dest.to_string_lossy(),
            "--password",
            "secret",
        ],
        &[],
    );
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    assert_eq!(
        std::fs::read(dest.join("hello.txt")).unwrap(),
        b"hello, 7z world\n"
    );
}
