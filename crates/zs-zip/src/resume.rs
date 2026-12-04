//! Resume support: which entries still need their data after an interrupted run.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use zs_core::SourceIdentity;
use zs_sink::{sanitize_entry_path, JournalEntry, JournalHeader};

use crate::plan::{EntryKind, ZipPlan};

/// CRC32 over every entry's name, size and CRC: changes whenever the archive's content does.
pub fn plan_crc(plan: &ZipPlan) -> u32 {
    let mut h = crc32fast::Hasher::new();
    for e in &plan.entries {
        h.update(e.name.as_bytes());
        h.update(&[0]);
        h.update(&e.uncompressed_size.to_le_bytes());
        h.update(&e.crc32.to_le_bytes());
    }
    h.finalize()
}

pub fn header_for(plan: &ZipPlan, id: &SourceIdentity) -> JournalHeader {
    JournalHeader {
        v: 1,
        container: "zip".into(),
        total_len: id.total_len,
        etag: id.etag.clone(),
        last_modified: id.last_modified.clone(),
        entries: plan.entries.len() as u64,
        plan_crc: plan_crc(plan),
    }
}

/// Entries that carry data (non-empty files) in plan order.
pub fn data_entries(plan: &ZipPlan) -> impl Iterator<Item = usize> + '_ {
    plan.entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            e.kind == EntryKind::File && !(e.uncompressed_size == 0 && e.compressed_size == 0)
        })
        .map(|(i, _)| i)
}

pub fn file_crc(path: &Path) -> Option<u32> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            return Some(h.finalize());
        }
        h.update(&buf[..n]);
    }
}

/// Positions (in `plan.entries`) of the entries whose data must still be extracted, and the
/// uncompressed bytes they add up to. An entry counts as done only when the journal lists it
/// with the same name, size and CRC, and its file exists with the right size (and, with
/// `verify`, the right CRC).
pub fn plan_with_resume(
    plan: &ZipPlan,
    dest: &Path,
    done: &[JournalEntry],
    verify: bool,
) -> (Vec<usize>, u64) {
    let journaled: HashSet<(usize, &str, u64, u32)> = done
        .iter()
        .map(|j| (j.i, j.name.as_str(), j.size, j.crc))
        .collect();
    let mut remaining = Vec::new();
    let mut bytes = 0u64;
    for pos in data_entries(plan) {
        let e = &plan.entries[pos];
        let finished =
            journaled.contains(&(e.index, e.name.as_str(), e.uncompressed_size, e.crc32))
                && sanitize_entry_path(&e.name).is_ok_and(|rel| {
                    let p = dest.join(rel.to_path_buf());
                    std::fs::symlink_metadata(&p)
                        .is_ok_and(|m| m.is_file() && m.len() == e.uncompressed_size)
                        && (!verify || file_crc(&p) == Some(e.crc32))
                });
        if !finished {
            remaining.push(pos);
            bytes += e.uncompressed_size;
        }
    }
    (remaining, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zs_core::Config;
    use zs_testkit::fixtures::{pseudo_random, zip_stored};
    use zs_testkit::MemSource;

    async fn plan3() -> (ZipPlan, Vec<(&'static str, Vec<u8>)>) {
        let files = vec![
            ("a.bin", pseudo_random(1, 500)),
            ("empty", vec![]),
            ("d/b.bin", pseudo_random(2, 700)),
            ("c.bin", pseudo_random(3, 900)),
        ];
        let plan = crate::plan_zip(&MemSource::new(zip_stored(&files)), &Config::default())
            .await
            .unwrap();
        (plan, files)
    }

    fn jentry(plan: &ZipPlan, name: &str) -> JournalEntry {
        let e = plan.entries.iter().find(|e| e.name == name).unwrap();
        JournalEntry {
            i: e.index,
            name: e.name.clone(),
            size: e.uncompressed_size,
            crc: e.crc32,
        }
    }

    fn write(dest: &Path, name: &str, data: &[u8]) {
        let p = dest.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, data).unwrap();
    }

    #[tokio::test]
    async fn nothing_journaled_means_everything_remains() {
        let (plan, _) = plan3().await;
        let d = tempfile::tempdir().unwrap();
        let (rem, bytes) = plan_with_resume(&plan, d.path(), &[], false);
        assert_eq!(rem.len(), 3, "the empty file carries no data");
        assert_eq!(bytes, 500 + 700 + 900);
    }

    #[tokio::test]
    async fn journaled_and_present_entries_are_skipped() {
        let (plan, files) = plan3().await;
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "a.bin", &files[0].1);
        write(d.path(), "d/b.bin", &files[2].1);
        let done = [jentry(&plan, "a.bin"), jentry(&plan, "d/b.bin")];
        let (rem, bytes) = plan_with_resume(&plan, d.path(), &done, false);
        assert_eq!(rem.len(), 1);
        assert_eq!(plan.entries[rem[0]].name, "c.bin");
        assert_eq!(bytes, 900);
    }

    #[tokio::test]
    async fn missing_wrong_size_or_unjournaled_files_are_redone() {
        let (plan, files) = plan3().await;
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "a.bin", &files[0].1[..100]); // wrong size
        write(d.path(), "c.bin", &files[3].1); // present but never journaled
        let done = [jentry(&plan, "a.bin"), jentry(&plan, "d/b.bin")]; // b.bin missing
        let (rem, _) = plan_with_resume(&plan, d.path(), &done, false);
        assert_eq!(rem.len(), 3);
    }

    #[tokio::test]
    async fn verify_catches_same_size_corruption() {
        let (plan, files) = plan3().await;
        let d = tempfile::tempdir().unwrap();
        let mut bad = files[0].1.clone();
        bad[10] ^= 1;
        write(d.path(), "a.bin", &bad);
        let done = [jentry(&plan, "a.bin")];
        assert_eq!(plan_with_resume(&plan, d.path(), &done, false).0.len(), 2);
        assert_eq!(plan_with_resume(&plan, d.path(), &done, true).0.len(), 3);
    }

    #[tokio::test]
    async fn header_reflects_identity_and_plan() {
        let (plan, _) = plan3().await;
        let id = SourceIdentity {
            total_len: 123,
            etag: Some("\"x\"".into()),
            last_modified: None,
            accepts_ranges: true,
        };
        let h = header_for(&plan, &id);
        assert_eq!((h.v, h.entries, h.total_len), (1, 4, 123));
        assert_eq!(h.plan_crc, plan_crc(&plan));
        let mut other = plan.clone();
        other.entries[0].crc32 ^= 1;
        assert_ne!(plan_crc(&other), plan_crc(&plan));
    }
}
