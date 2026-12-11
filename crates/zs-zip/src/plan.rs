//! Turns the central directory into a `ZipPlan`, and `plan_zip` which fetches it.

use futures::StreamExt;
use zs_core::{ByteRange, Config, Error, RangeSource, Result};

use crate::bytes::slice;
use crate::central::{parse_central, RawEntry, CD_SIG};
use crate::crypt::{payload_len, Encryption};
use crate::eocd::{find_eocd, find_zip64_locator, parse_zip64_eocd, ZIP64_EOCD_LEN};

const LOCAL_HEADER_MIN: u64 = 30;
const MIB: u64 = 1024 * 1024;
const MAX_CD_BYTES: u64 = 1024 * MIB;
/// Entries smaller than this are exempt from the compression-ratio check.
const RATIO_EXEMPT_BELOW: u64 = MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Stored,
    Deflate,
    /// Method 93, Zstandard (7-Zip, Info-ZIP 3.1+, `zip` 9).
    Zstd,
    Other(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipEntryPlan {
    /// Position in offset order (the order of `ZipPlan::entries`).
    pub index: usize,
    /// Decoded only; sanitised later in `zs-sink`.
    pub name: String,
    pub kind: EntryKind,
    pub method: Method,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub crc32: u32,
    pub local_offset: u64,
    /// `[local_offset, next entry's local_offset or central directory start)`.
    pub span: ByteRange,
    pub unix_mode: Option<u32>,
    /// `(date, time)` as stored; converted by the sink.
    pub dos_time: (u16, u16),
    /// The general purpose flags (bit 3 means a data descriptor follows the data).
    pub flags: u16,
    pub encryption: Encryption,
}

impl ZipPlan {
    /// Whether any file in the archive is password protected.
    pub fn is_encrypted(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.kind != EntryKind::Dir && e.encryption.is_encrypted())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZipPlan {
    /// Sorted by `local_offset`.
    pub entries: Vec<ZipEntryPlan>,
    pub cd: ByteRange,
    pub total_compressed: u64,
    pub total_uncompressed: u64,
}

fn classify(name: &str, version_made_by: u16, external_attrs: u32) -> (EntryKind, Option<u32>) {
    let mode = (version_made_by >> 8 == 3).then_some(external_attrs >> 16);
    let fmt = mode.map(|m| m & 0o170000);
    let kind = if fmt == Some(0o120000) {
        EntryKind::Symlink
    } else if name.ends_with('/') || fmt == Some(0o040000) || external_attrs & 0x10 != 0 {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    (kind, mode)
}

/// Builds the plan: sorts by offset, derives spans, rejects overlaps and enforces limits.
pub fn build_plan(raw: Vec<RawEntry>, cd: ByteRange, cfg: &Config) -> Result<ZipPlan> {
    let mut raw = raw;
    raw.sort_by_key(|e| e.local_offset);
    for pair in raw.windows(2) {
        if pair[0].local_offset == pair[1].local_offset {
            return Err(Error::Corrupt(
                "overlapping entries (duplicate offsets)".into(),
            ));
        }
    }
    let mut entries = Vec::with_capacity(raw.len());
    let (mut total_c, mut total_u) = (0u64, 0u64);
    for (i, e) in raw.iter().enumerate() {
        if e.local_offset >= cd.start {
            return Err(Error::Corrupt(format!(
                "entry {:?} starts inside or after the directory",
                e.name
            )));
        }
        let end = raw.get(i + 1).map_or(cd.start, |n| n.local_offset);
        let span = ByteRange::new(e.local_offset, end);
        let min_span = LOCAL_HEADER_MIN
            .checked_add(e.compressed_size)
            .ok_or_else(|| Error::Corrupt("entry size overflow".into()))?;
        if span.len() < min_span {
            return Err(Error::Corrupt(format!(
                "overlapping entries near {:?}",
                e.name
            )));
        }
        let method = match e.method {
            0 => Method::Stored,
            8 => Method::Deflate,
            93 => Method::Zstd,
            m => Method::Other(m),
        };
        if e.encryption.is_encrypted() && e.compressed_size < e.encryption.overhead() {
            return Err(Error::Corrupt(format!(
                "protected entry {:?} is shorter than its header",
                e.name
            )));
        }
        if method == Method::Stored
            && payload_len(e.compressed_size, e.encryption) != e.uncompressed_size
        {
            return Err(Error::Corrupt(format!(
                "stored entry {:?} has differing sizes",
                e.name
            )));
        }
        if e.uncompressed_size > cfg.max_entry_uncompressed {
            return Err(Error::LimitExceeded(format!(
                "entry {:?} declares {} bytes, over the per-entry limit",
                e.name, e.uncompressed_size
            )));
        }
        if e.uncompressed_size >= RATIO_EXEMPT_BELOW
            && e.uncompressed_size / e.compressed_size.max(1) > cfg.max_ratio
        {
            return Err(Error::LimitExceeded(format!(
                "entry {:?} compression ratio exceeds {}",
                e.name, cfg.max_ratio
            )));
        }
        total_u = total_u
            .checked_add(e.uncompressed_size)
            .filter(|t| *t <= cfg.max_total_uncompressed)
            .ok_or_else(|| Error::LimitExceeded("total uncompressed size over the limit".into()))?;
        total_c = total_c.saturating_add(e.compressed_size);
        let (kind, unix_mode) = classify(&e.name, e.version_made_by, e.external_attrs);
        entries.push(ZipEntryPlan {
            index: i,
            name: e.name.clone(),
            kind,
            method,
            compressed_size: e.compressed_size,
            uncompressed_size: e.uncompressed_size,
            crc32: e.crc32,
            local_offset: e.local_offset,
            span,
            unix_mode,
            dos_time: (e.dos_date, e.dos_time),
            flags: e.flags,
            encryption: e.encryption,
        });
    }
    Ok(ZipPlan {
        entries,
        cd,
        total_compressed: total_c,
        total_uncompressed: total_u,
    })
}

async fn fetch_bytes(src: &dyn RangeSource, r: ByteRange, cfg: &Config) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(r.len() as usize);
    let mut s = futures::stream::iter(r.split_blocks(cfg.block_size))
        .map(|b| src.read_range(b))
        .buffered(cfg.connections.max(1));
    while let Some(chunk) = s.next().await {
        out.extend_from_slice(&chunk?);
    }
    Ok(out)
}

/// Reads the tail and central directory and plans the whole archive. No decompression.
pub async fn plan_zip(src: &dyn RangeSource, cfg: &Config) -> Result<ZipPlan> {
    let total = src.identity().total_len;
    let no_eocd = || Error::Corrupt("no end of central directory".into());
    if total < 22 {
        return Err(no_eocd());
    }
    let first = total.min(65_536 + 22 + 20);
    let mut tail = src.read_suffix(first).await?;
    let (pos, eocd) = match find_eocd(&tail) {
        Ok(found) => found,
        Err(Error::Corrupt(_)) if total > first => {
            tail = src.read_suffix(total.min(200_000)).await?;
            find_eocd(&tail)?
        }
        Err(e) => return Err(e),
    };
    let tail_start = total - tail.len() as u64;
    let eocd_abs = tail_start + pos as u64;

    let multi_disk = || Error::Unsupported("multi-disk archives".into());
    let (entries, cd_off, cd_size, expected_end);
    if eocd.needs_zip64() {
        let loc = find_zip64_locator(&tail, pos)?.ok_or_else(|| {
            Error::Corrupt("missing zip64 end of central directory locator".into())
        })?;
        if loc.disk != 0 || loc.total_disks > 1 {
            return Err(multi_disk());
        }
        let rec_off = loc.eocd64_offset;
        if rec_off
            .checked_add(ZIP64_EOCD_LEN as u64)
            .is_none_or(|end| end > total)
        {
            return Err(Error::Corrupt("zip64 end record beyond end of file".into()));
        }
        let rec = if rec_off >= tail_start {
            slice(&tail, (rec_off - tail_start) as usize, ZIP64_EOCD_LEN)?.to_vec()
        } else {
            fetch_bytes(
                src,
                ByteRange::new(rec_off, rec_off + ZIP64_EOCD_LEN as u64),
                cfg,
            )
            .await?
        };
        let z = parse_zip64_eocd(&rec)?;
        if z.disk != 0 || z.cd_disk != 0 || z.entries_disk != z.entries_total {
            return Err(multi_disk());
        }
        (entries, cd_off, cd_size, expected_end) =
            (z.entries_total, z.cd_offset, z.cd_size, rec_off);
    } else {
        if eocd.disk != 0 || eocd.cd_disk != 0 || eocd.entries_disk != eocd.entries_total {
            return Err(multi_disk());
        }
        (entries, cd_off, cd_size, expected_end) = (
            eocd.entries_total as u64,
            eocd.cd_offset as u64,
            eocd.cd_size as u64,
            eocd_abs,
        );
    }

    if entries == 0 {
        return Ok(ZipPlan {
            entries: Vec::new(),
            cd: ByteRange::new(cd_off, cd_off),
            total_compressed: 0,
            total_uncompressed: 0,
        });
    }
    if entries > cfg.max_entries {
        return Err(Error::LimitExceeded(format!(
            "{entries} entries exceeds the limit"
        )));
    }
    if cd_size > MAX_CD_BYTES {
        return Err(Error::LimitExceeded("central directory over 1 GiB".into()));
    }
    let cd_end = cd_off
        .checked_add(cd_size)
        .filter(|end| *end <= total && *end <= expected_end)
        .ok_or_else(|| Error::Corrupt("central directory lies beyond the end record".into()))?;

    let buf: Vec<u8> = if cd_off >= tail_start {
        slice(&tail, (cd_off - tail_start) as usize, cd_size as usize)?.to_vec()
    } else {
        fetch_bytes(src, ByteRange::new(cd_off, cd_end), cfg).await?
    };
    if !buf.starts_with(&CD_SIG) {
        // Offsets that point at the wrong bytes while the directory should end right at the
        // end record mean something was prepended to the archive (an SFX stub, say).
        return Err(if cd_end < expected_end {
            Error::Unsupported("prepended data".into())
        } else {
            Error::Corrupt("central directory does not start with a header".into())
        });
    }
    let raw = parse_central(&buf, entries, cfg)?;
    build_plan(raw, ByteRange::new(cd_off, cd_end), cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};

    use zs_core::{ByteStream, SourceIdentity};
    use zs_testkit::fixtures::{
        compressible, pseudo_random, zip64, zip_deflate, zip_mixed, zip_stored,
    };
    use zs_testkit::MemSource;

    /// Counts every request and byte the planner asks for.
    struct Counting {
        inner: MemSource,
        requests: AtomicU64,
        bytes: AtomicU64,
    }

    impl Counting {
        fn new(data: Vec<u8>) -> Self {
            Self {
                inner: MemSource::new(data),
                requests: AtomicU64::new(0),
                bytes: AtomicU64::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl RangeSource for Counting {
        fn identity(&self) -> &SourceIdentity {
            self.inner.identity()
        }
        async fn read_range(&self, r: ByteRange) -> Result<bytes::Bytes> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.bytes.fetch_add(r.len(), Ordering::SeqCst);
            self.inner.read_range(r).await
        }
        async fn read_suffix(&self, n: u64) -> Result<bytes::Bytes> {
            let b = self.inner.read_suffix(n).await?;
            self.requests.fetch_add(1, Ordering::SeqCst);
            self.bytes.fetch_add(b.len() as u64, Ordering::SeqCst);
            Ok(b)
        }
        async fn open_full_stream(&self) -> Result<ByteStream> {
            self.inner.open_full_stream().await
        }
    }

    async fn plan_of(zip: &[u8]) -> (Result<ZipPlan>, u64, u64) {
        let src = Counting::new(zip.to_vec());
        let r = plan_zip(&src, &Config::default()).await;
        (
            r,
            src.requests.load(Ordering::SeqCst),
            src.bytes.load(Ordering::SeqCst),
        )
    }

    type Facts = BTreeMap<String, (u64, u64, u32, bool)>;

    fn facts_from_zip_crate(zip: &[u8]) -> Facts {
        let mut ar = zip::ZipArchive::new(Cursor::new(zip.to_vec())).unwrap();
        let mut m = BTreeMap::new();
        for i in 0..ar.len() {
            let f = ar.by_index_raw(i).unwrap();
            m.insert(
                f.name().unwrap().to_string(),
                (f.size(), f.compressed_size(), f.crc32(), f.is_dir()),
            );
        }
        m
    }

    fn facts_from_plan(plan: &ZipPlan) -> Facts {
        plan.entries
            .iter()
            .map(|e| {
                (
                    e.name.clone(),
                    (
                        e.uncompressed_size,
                        e.compressed_size,
                        e.crc32,
                        e.kind == EntryKind::Dir,
                    ),
                )
            })
            .collect()
    }

    fn assert_matches_zip_crate(zip: &[u8], plan: &ZipPlan) {
        assert_eq!(facts_from_plan(plan), facts_from_zip_crate(zip));
        // Offset order, contiguous spans, last span ends at the directory.
        for (i, e) in plan.entries.iter().enumerate() {
            assert_eq!(e.index, i);
            let want_end = plan
                .entries
                .get(i + 1)
                .map_or(plan.cd.start, |n| n.local_offset);
            assert_eq!(e.span, ByteRange::new(e.local_offset, want_end));
        }
        assert_eq!(
            plan.total_uncompressed,
            plan.entries
                .iter()
                .map(|e| e.uncompressed_size)
                .sum::<u64>()
        );
    }

    fn sample() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("docs/", Vec::new()),
            ("docs/readme.txt", compressible(1, 20_000)),
            ("data.bin", pseudo_random(2, 5_000)),
            ("empty.txt", Vec::new()),
            ("caf\u{e9}/\u{65e5}\u{672c}.txt", compressible(3, 700)),
        ]
    }

    // ---- byte-patching helpers for hostile archives ----

    fn rd16(b: &[u8], p: usize) -> usize {
        u16::from_le_bytes([b[p], b[p + 1]]) as usize
    }
    fn rd32(b: &[u8], p: usize) -> usize {
        u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]) as usize
    }
    fn eocd_pos(b: &[u8]) -> usize {
        find_eocd(b).unwrap().0
    }
    fn cd_positions(b: &[u8]) -> Vec<usize> {
        let e = eocd_pos(b);
        let (n, mut p) = (rd16(b, e + 10), rd32(b, e + 16));
        let mut v = Vec::new();
        for _ in 0..n {
            v.push(p);
            p += 46 + rd16(b, p + 28) + rd16(b, p + 30) + rd16(b, p + 32);
        }
        v
    }
    fn put32(b: &mut [u8], p: usize, v: u32) {
        b[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn with_comment(mut b: Vec<u8>, comment: &[u8]) -> Vec<u8> {
        let e = eocd_pos(&b);
        b[e + 20..e + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        b.extend_from_slice(comment);
        b
    }
    /// Rewrites the end of a plain zip into Zip64 EOCD + locator + marker-filled EOCD.
    fn to_zip64_end(b: &[u8]) -> Vec<u8> {
        let e = eocd_pos(b);
        let (n, cd_size, cd_off) = (
            rd16(b, e + 10) as u64,
            rd32(b, e + 12) as u64,
            rd32(b, e + 16) as u64,
        );
        let mut out = b[..e].to_vec();
        let rec_off = out.len() as u64;
        out.extend([0x50, 0x4B, 0x06, 0x06]);
        out.extend(44u64.to_le_bytes());
        out.extend([45, 0, 45, 0]);
        out.extend(0u32.to_le_bytes());
        out.extend(0u32.to_le_bytes());
        for v in [n, n, cd_size, cd_off] {
            out.extend(v.to_le_bytes());
        }
        out.extend([0x50, 0x4B, 0x06, 0x07]);
        out.extend(0u32.to_le_bytes());
        out.extend(rec_off.to_le_bytes());
        out.extend(1u32.to_le_bytes());
        out.extend([0x50, 0x4B, 0x05, 0x06, 0, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF]);
        out.extend([0xFF; 8]);
        out.extend([0, 0]);
        out
    }

    // ---- positive cases ----

    #[tokio::test]
    async fn deflate_multi_file_matches_zip_crate() {
        let z = zip_deflate(&sample());
        let (plan, reqs, bytes) = plan_of(&z).await;
        let plan = plan.unwrap();
        assert_matches_zip_crate(&z, &plan);
        assert_eq!(plan.entries.len(), 5);
        assert!(plan
            .entries
            .iter()
            .all(|e| e.kind == EntryKind::Dir || e.method == Method::Deflate));
        assert!(reqs <= 2, "{reqs} requests");
        assert!(bytes < 100_000, "{bytes} bytes");
    }

    #[tokio::test]
    async fn stored_and_mixed_methods() {
        let z = zip_stored(&sample());
        let plan = plan_of(&z).await.0.unwrap();
        assert_matches_zip_crate(&z, &plan);
        assert!(plan
            .entries
            .iter()
            .all(|e| e.kind == EntryKind::Dir || e.method == Method::Stored));

        let z = zip_mixed(&sample());
        let plan = plan_of(&z).await.0.unwrap();
        assert_matches_zip_crate(&z, &plan);
        let methods: Vec<_> = plan
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::File)
            .map(|e| e.method)
            .collect();
        assert!(methods.contains(&Method::Stored) && methods.contains(&Method::Deflate));
    }

    #[tokio::test]
    async fn empty_archive_has_no_entries() {
        let z = zip_deflate(&[]);
        let (plan, reqs, _) = plan_of(&z).await;
        let plan = plan.unwrap();
        assert!(plan.entries.is_empty());
        assert_eq!((plan.total_compressed, plan.total_uncompressed), (0, 0));
        assert!(reqs <= 1);
    }

    #[tokio::test]
    async fn archive_comment_of_100_bytes() {
        let z = with_comment(zip_deflate(&sample()), &[b'x'; 100]);
        let plan = plan_of(&z).await.0.unwrap();
        assert_matches_zip_crate(&z, &plan);
    }

    #[tokio::test]
    async fn fake_eocd_signature_inside_comment() {
        let mut comment = vec![b'-'; 5];
        comment.extend([0x50, 0x4B, 0x05, 0x06]);
        comment.extend([0u8; 30]);
        let z = with_comment(zip_deflate(&sample()), &comment);
        let plan = plan_of(&z).await.0.unwrap();
        assert_eq!(plan.entries.len(), 5);
    }

    #[tokio::test]
    async fn zip_crate_forced_zip64_entries() {
        let z = zip64(&sample());
        let plan = plan_of(&z).await.0.unwrap();
        assert_matches_zip_crate(&z, &plan);
    }

    #[tokio::test]
    async fn real_zip64_end_records() {
        let z = to_zip64_end(&zip_deflate(&sample()));
        let (plan, reqs, _) = plan_of(&z).await;
        let plan = plan.unwrap();
        assert_eq!(plan.entries.len(), 5);
        assert_eq!(plan.entries[1].name, "docs/readme.txt");
        assert!(reqs <= 2, "{reqs} requests");
    }

    #[tokio::test]
    async fn directories_unicode_and_empty_files() {
        let z = zip_deflate(&sample());
        let plan = plan_of(&z).await.0.unwrap();
        let by: BTreeMap<_, _> = plan.entries.iter().map(|e| (e.name.as_str(), e)).collect();
        assert_eq!(by["docs/"].kind, EntryKind::Dir);
        assert_eq!(by["docs/readme.txt"].kind, EntryKind::File);
        assert_eq!(by["empty.txt"].uncompressed_size, 0);
        assert!(by.contains_key("caf\u{e9}/\u{65e5}\u{672c}.txt"));
        // Spans really contain the data: a span is at least header + compressed size.
        for e in &plan.entries {
            assert!(e.span.len() >= 30 + e.compressed_size);
        }
    }

    #[tokio::test]
    async fn seventy_thousand_entries_use_the_zip64_end_record() {
        let owned: Vec<(String, Vec<u8>)> =
            (0..70_000).map(|i| (format!("f{i}"), Vec::new())).collect();
        let entries: Vec<(&str, Vec<u8>)> =
            owned.iter().map(|(n, d)| (n.as_str(), d.clone())).collect();
        let z = zip_stored(&entries);
        let (plan, reqs, _) = plan_of(&z).await;
        let plan = plan.unwrap();
        assert_eq!(plan.entries.len(), 70_000);
        assert_eq!(plan.entries[69_999].name, "f69999");
        assert!(reqs <= 3, "{reqs} requests");
    }

    // ---- negative cases ----

    #[tokio::test]
    async fn truncated_file_is_corrupt() {
        let z = zip_deflate(&sample());
        for cut in [30, 10, 1, z.len() - 1, z.len()] {
            let r = plan_of(&z[..z.len().saturating_sub(cut)]).await.0;
            assert!(matches!(r, Err(Error::Corrupt(_))), "cut {cut}: {r:?}");
        }
    }

    #[tokio::test]
    async fn a_protected_entry_is_planned_and_reported() {
        let mut z = zip_deflate(&sample());
        let p = cd_positions(&z)[1];
        z[p + 8] |= 1;
        let plan = plan_of(&z).await.0.unwrap();
        assert!(plan.is_encrypted());
        assert_eq!(plan.entries[1].encryption, Encryption::ZipCrypto);
        assert_eq!(plan.entries[0].encryption, Encryption::None);
    }

    #[tokio::test]
    async fn strong_encryption_is_unsupported() {
        let mut z = zip_deflate(&sample());
        let p = cd_positions(&z)[1];
        z[p + 8] |= 0x41;
        assert!(matches!(plan_of(&z).await.0, Err(Error::Unsupported(_))));
    }

    #[tokio::test]
    async fn duplicate_offsets_are_corrupt() {
        let mut z = zip_deflate(&sample());
        let ps = cd_positions(&z);
        let first = rd32(&z, ps[0] + 42) as u32;
        put32(&mut z, ps[1] + 42, first);
        assert!(matches!(plan_of(&z).await.0, Err(Error::Corrupt(_))));
    }

    #[tokio::test]
    async fn entry_claiming_more_data_than_fits_is_corrupt() {
        let mut z = zip_stored(&sample());
        let ps = cd_positions(&z);
        // Inflate entry 1's sizes far beyond its span (both fields, so Stored stays consistent).
        put32(&mut z, ps[1] + 20, 900_000);
        put32(&mut z, ps[1] + 24, 900_000);
        assert!(matches!(plan_of(&z).await.0, Err(Error::Corrupt(_))));
    }

    #[tokio::test]
    async fn directory_offset_beyond_file_is_corrupt() {
        let mut z = zip_deflate(&sample());
        let e = eocd_pos(&z);
        let beyond = z.len() as u32 + 1000;
        put32(&mut z, e + 16, beyond);
        assert!(matches!(plan_of(&z).await.0, Err(Error::Corrupt(_))));
    }

    #[tokio::test]
    async fn prepended_junk_is_unsupported() {
        let mut z = vec![0xABu8; 777];
        z.extend(zip_deflate(&sample()));
        let r = plan_of(&z).await.0;
        assert!(
            matches!(&r, Err(Error::Unsupported(m)) if m.contains("prepended")),
            "{r:?}"
        );
    }

    #[tokio::test]
    async fn multi_disk_is_unsupported() {
        let mut z = zip_deflate(&sample());
        let e = eocd_pos(&z);
        z[e + 4] = 1;
        assert!(matches!(plan_of(&z).await.0, Err(Error::Unsupported(_))));
    }

    #[tokio::test]
    async fn limits_are_enforced() {
        let z = zip_deflate(&[("big", vec![0u8; 3_000_000])]); // ratio far above 2000? use tight config
        let src = MemSource::new(z.clone());
        let cfg = Config {
            max_ratio: 10,
            ..Config::default()
        };
        assert!(matches!(
            plan_zip(&src, &cfg).await,
            Err(Error::LimitExceeded(_))
        ));
        let cfg = Config {
            max_entry_uncompressed: 1000,
            ..Config::default()
        };
        assert!(matches!(
            plan_zip(&src, &cfg).await,
            Err(Error::LimitExceeded(_))
        ));
        let cfg = Config {
            max_total_uncompressed: 1000,
            ..Config::default()
        };
        assert!(matches!(
            plan_zip(&src, &cfg).await,
            Err(Error::LimitExceeded(_))
        ));
        let cfg = Config {
            max_entries: 0,
            ..Config::default()
        };
        assert!(matches!(
            plan_zip(&src, &cfg).await,
            Err(Error::LimitExceeded(_))
        ));
        // Small entries are exempt from the ratio check.
        let small = zip_deflate(&[("zeros", vec![0u8; 100_000])]);
        let cfg = Config {
            max_ratio: 2,
            ..Config::default()
        };
        assert!(plan_zip(&MemSource::new(small), &cfg).await.is_ok());
    }

    #[tokio::test]
    async fn symlink_and_mode_are_reported() {
        let mut z = zip_stored(&[("link", b"target".to_vec()), ("plain", b"x".to_vec())]);
        let ps = cd_positions(&z);
        // version made by = Unix (3), mode = symlink 0o120777
        z[ps[0] + 5] = 3;
        put32(&mut z, ps[0] + 38, 0o120777u32 << 16);
        let plan = plan_of(&z).await.0.unwrap();
        let link = plan.entries.iter().find(|e| e.name == "link").unwrap();
        assert_eq!(link.kind, EntryKind::Symlink);
        assert_eq!(link.unix_mode, Some(0o120777));
        let plain = plan.entries.iter().find(|e| e.name == "plain").unwrap();
        assert_eq!(plain.kind, EntryKind::File);
    }

    #[tokio::test]
    async fn large_directory_outside_the_tail_is_fetched_by_range() {
        // ~2000 entries with long names put the directory well past 64 KiB of tail.
        let owned: Vec<(String, Vec<u8>)> = (0..2_000)
            .map(|i| {
                (
                    format!("some/long/directory/name/file_number_{i:06}.dat"),
                    vec![b'a'; 10],
                )
            })
            .collect();
        let entries: Vec<(&str, Vec<u8>)> =
            owned.iter().map(|(n, d)| (n.as_str(), d.clone())).collect();
        let z = zip_stored(&entries);
        let (plan, reqs, _) = plan_of(&z).await;
        assert_eq!(plan.unwrap().entries.len(), 2_000);
        assert!(reqs <= 3, "{reqs}");
    }
}
