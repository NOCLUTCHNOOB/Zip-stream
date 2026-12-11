//! A protected zip: the window learns it needs a password, and the run asks for it, refuses a
//! wrong one, and extracts with the right one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use zs_app::{look, run, Action, CancellationToken, Job, Kind, Progress};
use zs_testkit::fixtures::zip_stored;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../zs-zip/tests/data")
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
async fn the_window_is_told_a_zip_needs_a_password() {
    let d = tempfile::tempdir().unwrap();
    for name in ["zipcrypto.zip", "aes256.zip"] {
        let found = look(
            &fixture(name).to_string_lossy(),
            d.path(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(found.encrypted, "{name}");
        assert_eq!(found.kind, Kind::File);
        assert_eq!(found.actions.first(), Some(&Action::Extract), "{name}");
        assert!(found.note.is_none(), "{name}: {:?}", found.note);
    }
    let plain = d.path().join("plain.zip");
    std::fs::write(&plain, zip_stored(&[("a.txt", b"hi".to_vec())])).unwrap();
    let found = look(&plain.to_string_lossy(), d.path(), CancellationToken::new())
        .await
        .unwrap();
    assert!(!found.encrypted);
}

#[tokio::test]
async fn a_missing_or_wrong_password_asks_again_and_the_right_one_extracts() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("out");
    let archive = fixture("aes256.zip");

    let missing = go(job(&archive, &out, None)).await.unwrap_err();
    assert!(missing.password, "{missing:?}");
    assert!(
        missing.message.contains("Enter the password"),
        "{missing:?}"
    );

    let wrong = go(job(&archive, &out, Some("nope"))).await.unwrap_err();
    assert!(wrong.password, "{wrong:?}");
    assert!(wrong.message.contains("doesn't match"), "{wrong:?}");
    assert!(!wrong.detail.contains("nope"));

    // An empty box counts as no password.
    let empty = go(job(&archive, &out, Some(""))).await.unwrap_err();
    assert!(empty.password, "{empty:?}");

    let done = go(job(&archive, &out, Some("secret"))).await.unwrap();
    assert!(done.complete, "{:?}", done.notes);
    assert_eq!(
        std::fs::read(out.join("hello.txt")).unwrap(),
        b"hello, protected world\n"
    );
}

#[tokio::test]
async fn other_failures_do_not_ask_for_a_password() {
    let d = tempfile::tempdir().unwrap();
    let junk = d.path().join("junk.zip");
    std::fs::write(&junk, b"PK\x03\x04 not really a zip at all, just bytes").unwrap();
    let f = go(job(&junk, &d.path().join("o"), Some("x")))
        .await
        .unwrap_err();
    assert!(!f.password, "{f:?}");
}
