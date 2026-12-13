#![cfg(feature = "rar")]
//! A protected RAR: the window learns it needs a password (also when the file names are
//! hidden), and the run asks for it, refuses a wrong one, and extracts with the right one.
//! The archives were made by the real `rar` tool (see `tests/fixtures/README.md`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zs_app::{look, run, Action, CancellationToken, Job, Progress};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name)
}

fn job(input: &Path, dest: &Path, password: Option<&str>) -> Job {
    let mut json = serde_json::json!({
        "input": input.to_string_lossy(),
        "action": "extract",
        "dest": dest.to_string_lossy(),
        "replace": false,
    });
    if let Some(p) = password {
        json["password"] = p.into();
    }
    serde_json::from_value(json).unwrap()
}

async fn go(j: Job) -> Result<zs_app::Done, zs_app::Failure> {
    run(j, CancellationToken::new(), Arc::new(Progress::default())).await
}

#[tokio::test]
async fn the_window_is_told_a_rar_needs_a_password() {
    let d = tempfile::tempdir().unwrap();
    for name in [
        "rar5_encrypted.rar",
        "rar5_encrypted_headers.rar",
        "rar4_encrypted.rar",
        "rar4_encrypted_headers.rar",
    ] {
        let found = look(
            &fixture(name).to_string_lossy(),
            d.path(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(found.encrypted, "{name}");
        assert_eq!(found.actions.first(), Some(&Action::Extract), "{name}");
    }
    let found = look(
        &fixture("rar5_tree.rar").to_string_lossy(),
        d.path(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(!found.encrypted);
}

#[tokio::test]
async fn a_missing_or_wrong_password_asks_again_and_the_right_one_extracts() {
    let d = tempfile::tempdir().unwrap();
    for name in [
        "rar5_encrypted.rar",
        "rar5_encrypted_headers.rar",
        "rar2_encrypted.rar",
    ] {
        let archive = fixture(name);
        let out = d.path().join(format!("out-{name}"));

        let missing = go(job(&archive, &out, None)).await.unwrap_err();
        assert!(missing.password, "{name}: {missing:?}");
        assert!(
            missing.message.contains("Enter the password"),
            "{missing:?}"
        );

        let wrong = go(job(&archive, &out, Some("nope"))).await.unwrap_err();
        assert!(wrong.password, "{name}: {wrong:?}");
        assert!(wrong.message.contains("doesn't match"), "{wrong:?}");
        assert!(!wrong.detail.contains("nope"));
        assert!(!out.join("stest1.txt").exists() && !out.join("FILE1.TXT").exists());

        let done = go(job(&archive, &out, Some("password")))
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "{name}: {e:?} {:?}",
                    std::fs::read_to_string(out.join(".zipstream/journal.jsonl"))
                )
            });
        assert!(done.complete, "{name}: {:?}", done.notes);
        let first = if name.starts_with("rar2") {
            "FILE1.TXT"
        } else {
            "stest1.txt"
        };
        assert!(out.join(first).is_file(), "{name}");
    }
}
