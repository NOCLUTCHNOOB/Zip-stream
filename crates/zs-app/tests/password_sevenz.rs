//! A protected 7z: the window learns it needs a password (even when the file list is hidden),
//! and the run asks for it, refuses a wrong one, and extracts with the right one.

use std::path::Path;
use std::sync::Arc;

use zs_app::{look, run, Action, CancellationToken, Job, Progress};
use zs_testkit::sevenz::{lzma2, sevenz, sevenz_encrypted, Item};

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

fn archive(dir: &Path, name: &str, header: bool) -> std::path::PathBuf {
    let items = [Item::File("hello.txt", b"hello, 7z world\n".to_vec())];
    let p = dir.join(name);
    std::fs::write(&p, sevenz_encrypted(&items, "secret", header)).unwrap();
    p
}

#[tokio::test]
async fn the_window_is_told_a_7z_needs_a_password() {
    let d = tempfile::tempdir().unwrap();
    for (name, header) in [("data.7z", false), ("both.7z", true)] {
        let p = archive(d.path(), name, header);
        let found = look(&p.to_string_lossy(), d.path(), CancellationToken::new())
            .await
            .unwrap();
        assert!(found.encrypted, "{name}");
        assert_eq!(found.actions.first(), Some(&Action::Extract), "{name}");
        assert!(found.note.is_none(), "{name}: {:?}", found.note);
    }
    let plain = d.path().join("plain.7z");
    let items = [Item::File("a.txt", b"hi".to_vec())];
    std::fs::write(&plain, sevenz(&items, 0, lzma2())).unwrap();
    let found = look(&plain.to_string_lossy(), d.path(), CancellationToken::new())
        .await
        .unwrap();
    assert!(!found.encrypted);
}

#[tokio::test]
async fn a_missing_or_wrong_password_asks_again_and_the_right_one_extracts() {
    let d = tempfile::tempdir().unwrap();
    for (name, header) in [("data.7z", false), ("both.7z", true)] {
        let archive = archive(d.path(), name, header);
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

        let done = go(job(&archive, &out, Some("secret"))).await.unwrap();
        assert!(done.complete, "{name}: {:?}", done.notes);
        assert_eq!(
            std::fs::read(out.join("hello.txt")).unwrap(),
            b"hello, 7z world\n"
        );
    }
}
