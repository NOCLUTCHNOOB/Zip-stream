#![cfg(feature = "rar")]
//! The real `zipstream` binary on protected RAR archives (made by the real `rar` tool, see
//! `tests/fixtures/README.md`).

use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn run(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut c = Command::cargo_bin("zipstream").unwrap();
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
fn a_protected_rar_takes_the_password_from_a_flag_or_the_environment() {
    for (name, how, first) in [
        ("rar5_encrypted_headers.rar", "flag", "stest1.txt"),
        ("rar4_encrypted_headers.rar", "env", "file1.txt"),
        ("rar2_encrypted.rar", "flag", "FILE1.TXT"),
    ] {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("out");
        let file = fixture(name);
        let (file, dest_s) = (file.to_string_lossy(), dest.to_string_lossy());
        let o = if how == "flag" {
            run(&["extract", &file, &dest_s, "--password", "password"], &[])
        } else {
            run(&["extract", &file, &dest_s], &[("ZS_PASSWORD", "password")])
        };
        assert_eq!(o.status.code(), Some(0), "{name}: {}", err(&o));
        assert!(dest.join(first).is_file(), "{name}");
    }
}

#[test]
fn a_missing_or_wrong_rar_password_fails_clearly_and_writes_nothing() {
    for name in [
        "rar5_encrypted.rar",
        "rar5_encrypted_headers.rar",
        "rar4_encrypted.rar",
    ] {
        for (pass, want) in [
            (None, "password is needed"),
            (Some("nope"), "wrong password"),
        ] {
            let d = tempfile::tempdir().unwrap();
            let dest = d.path().join("out");
            let file = fixture(name);
            let (file, dest_s) = (file.to_string_lossy(), dest.to_string_lossy());
            let o = match pass {
                None => run(&["extract", &file, &dest_s], &[]),
                Some(p) => run(&["extract", &file, &dest_s, "--password", p], &[]),
            };
            assert_ne!(o.status.code(), Some(0), "{name}");
            assert!(err(&o).contains(want), "{name}: {}", err(&o));
            let written = std::fs::read_dir(&dest)
                .map(|r| {
                    r.flatten()
                        .filter(|e| e.file_name() != ".zipstream")
                        .count()
                })
                .unwrap_or(0);
            assert_eq!(
                written, 0,
                "{name}: wrote files before checking the password"
            );
        }
    }
}
