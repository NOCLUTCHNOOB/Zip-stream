//! Password-protected zips made by Info-ZIP and 7-Zip extract, and the wrong cases fail clearly.

use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zs_core::{Config, Error, Password, ProgressEvent, ProgressSink, Result};
use zs_sink::SinkOptions;
use zs_testkit::MemSource;
use zs_zip::{extract_zip, plan_zip, ExtractOptions, ExtractReport, JournalOptions};

struct Quiet;
impl ProgressSink for Quiet {
    fn on_event(&self, _: ProgressEvent) {}
}

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

async fn extract(zip: Vec<u8>, dest: &Path, password: Option<&str>) -> Result<ExtractReport> {
    extract_with(zip, dest, password, None).await
}

async fn extract_with(
    zip: Vec<u8>,
    dest: &Path,
    password: Option<&str>,
    journal: Option<JournalOptions>,
) -> Result<ExtractReport> {
    let src = Arc::new(MemSource::new(zip).with_etag("\"p\""));
    let cfg = Config::default();
    let plan = plan_zip(&*src, &cfg).await?;
    extract_zip(
        src,
        plan,
        ExtractOptions {
            cfg,
            dest: dest.to_path_buf(),
            sink: SinkOptions::default(),
            progress: Arc::new(Quiet),
            cancel: CancellationToken::new(),
            journal,
            check_space: false,
            password: password.map(Password::new),
        },
    )
    .await
}

fn stored_bin() -> Vec<u8> {
    (0..5000u32).map(|i| ((i * 7) % 251) as u8).collect()
}

fn big_txt() -> Vec<u8> {
    (0..3000)
        .map(|i| format!("line {i} of the big file\n"))
        .collect::<String>()
        .into_bytes()
}

fn read(dest: &Path, name: &str) -> Vec<u8> {
    std::fs::read(dest.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn assert_all(dest: &Path, with_big: bool) {
    assert_eq!(read(dest, "hello.txt"), b"hello, protected world\n");
    assert_eq!(read(dest, "stored.bin"), stored_bin());
    if with_big {
        assert_eq!(read(dest, "big.txt"), big_txt());
        assert_eq!(read(dest, "empty.txt"), b"");
        assert_eq!(read(dest, "sub/inner.txt"), b"inside a folder\n");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zipcrypto_from_info_zip_extracts() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = extract(fixture("zipcrypto.zip"), &dest, Some("secret"))
        .await
        .unwrap();
    assert_eq!(r.files, 5);
    assert_all(&dest, true);
}

#[tokio::test(flavor = "multi_thread")]
async fn zipcrypto_with_a_data_descriptor_extracts() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    extract(fixture("streamed.zip"), &dest, Some("secret"))
        .await
        .unwrap();
    assert_eq!(read(&dest, "-"), b"hello, protected world\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn aes_of_every_strength_from_7zip_extracts() {
    for name in ["aes128.zip", "aes192.zip", "aes256.zip"] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        extract(fixture(name), &dest, Some("secret"))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_all(&dest, true);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_aes_extracts() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    extract(fixture("aes256store.zip"), &dest, Some("secret"))
        .await
        .unwrap();
    assert_all(&dest, false);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_password_with_accents_works() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    extract(fixture("unicode_zipcrypto.zip"), &dest, Some("pässwörd"))
        .await
        .unwrap();
    assert_eq!(read(&dest, "uni.txt"), b"unicode ok\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_password_is_asked_for_before_anything_is_written() {
    for name in ["zipcrypto.zip", "aes256.zip", "streamed.zip"] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = extract(fixture(name), &dest, None).await;
        assert!(matches!(r, Err(Error::PasswordRequired)), "{name}: {r:?}");
        let written = dest.exists() && std::fs::read_dir(&dest).unwrap().next().is_some();
        assert!(!written, "{name} wrote something before asking");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_is_refused_before_anything_is_written() {
    for name in [
        "zipcrypto.zip",
        "aes128.zip",
        "aes192.zip",
        "aes256.zip",
        "aes256store.zip",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = extract(fixture(name), &dest, Some("not the password")).await;
        assert!(matches!(r, Err(Error::WrongPassword)), "{name}: {r:?}");
        let written = dest.exists() && std::fs::read_dir(&dest).unwrap().next().is_some();
        assert!(!written, "{name} wrote something before refusing");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archive_without_protected_files_ignores_the_password() {
    // A plain zip: the password is simply not used.
    let zip = zs_testkit::fixtures::zip_stored(&[("a.txt", b"plain".to_vec())]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    extract(zip, &dest, Some("anything")).await.unwrap();
    assert_eq!(read(&dest, "a.txt"), b"plain");
}

/// Where the encrypted bytes of `name` start, from the archive's own directory.
async fn data_start(zip: &[u8], name: &str) -> (usize, usize) {
    let src = MemSource::new(zip.to_vec());
    let plan = plan_zip(&src, &Config::default()).await.unwrap();
    let e = plan.entries.iter().find(|e| e.name == name).unwrap();
    let o = e.local_offset as usize;
    let name_len = u16::from_le_bytes([zip[o + 26], zip[o + 27]]) as usize;
    let extra_len = u16::from_le_bytes([zip[o + 28], zip[o + 29]]) as usize;
    (o + 30 + name_len + extra_len, e.compressed_size as usize)
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_aes_data_is_caught() {
    for name in ["aes128.zip", "aes256.zip"] {
        let mut zip = fixture(name);
        let (start, len) = data_start(&zip, "stored.bin").await;
        // Inside the ciphertext, not in the salt, check bytes or the code at the end.
        zip[start + len / 2] ^= 0x40;
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = extract(zip, &dest, Some("secret")).await;
        assert!(matches!(r, Err(Error::Corrupt(_))), "{name}: {r:?}");
        assert!(!dest.join("stored.bin").exists(), "{name} left a bad file");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_authentication_code_is_caught_even_for_a_deflated_file() {
    let mut zip = fixture("aes256.zip");
    let (start, len) = data_start(&zip, "big.txt").await;
    // The last byte belongs to the authentication code.
    zip[start + len - 1] ^= 0x01;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = extract(zip, &dest, Some("secret")).await;
    assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
    assert!(!dest.join("big.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn changed_zipcrypto_data_is_caught() {
    let mut zip = fixture("zipcrypto.zip");
    let (start, len) = data_start(&zip, "stored.bin").await;
    zip[start + 12 + (len - 12) / 2] ^= 0x40;
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    let r = extract(zip, &dest, Some("secret")).await;
    assert!(
        matches!(r, Err(Error::CrcMismatch { .. })),
        "stored data with a changed byte must fail its CRC: {r:?}"
    );
    assert!(!dest.join("stored.bin").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protected_zip_extracts_with_the_resume_journal_on() {
    for name in ["zipcrypto.zip", "aes256.zip", "aes256store.zip"] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out");
        let r = extract_with(
            fixture(name),
            &dest,
            Some("secret"),
            Some(JournalOptions::default()),
        )
        .await
        .unwrap();
        assert!(r.files >= 2, "{name}: {r:?}");
        assert_all(&dest, name != "aes256store.zip");
    }
}
