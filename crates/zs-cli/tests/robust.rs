//! Stable-toolchain companion of the `fuzz/` targets: every parser that sees untrusted bytes
//! is fed thousands of mutated seeds and random buffers. Success means no panic, no hang
//! and no runaway memory (peak RSS is checked at the end, on Linux). The libFuzzer targets in
//! `fuzz/` explore far deeper; this keeps a floor under every `cargo test` run.

use std::io::Cursor;
use std::sync::Arc;

use zs_core::{Config, RangeSource};
use zs_sink::{sanitize_entry_path, sanitize_entry_path_with};
use zs_stream::sevenz::plan::read_archive;
use zs_stream::xz::parse_layout;
use zs_stream::zstd_seekable::parse_table;
use zs_testkit::fixtures::{
    compressible, pseudo_random, xz_multiblock, zip64, zip_deflate, zip_stored, zstd_seekable,
};
use zs_testkit::sevenz::{lzma2, sevenz, Item};
use zs_testkit::MemSource;
use zs_zip::central::parse_central;
use zs_zip::eocd::{find_eocd, parse_zip64_eocd};
use zs_zip::local::read_local_header;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// One random mutation of `seed`.
fn mutate(seed: &[u8], r: &mut Rng) -> Vec<u8> {
    let mut v = seed.to_vec();
    for _ in 0..1 + r.below(4) {
        if v.is_empty() {
            v.push(r.next() as u8);
            continue;
        }
        let i = r.below(v.len());
        match r.below(8) {
            0 => v[i] ^= 1 << r.below(8),
            1 => v[i] = r.next() as u8,
            2 => v.truncate(i),
            3 => v.insert(i, r.next() as u8),
            4 => {
                let end = (i + 1 + r.below(8)).min(v.len());
                v[i..end].fill(0xFF);
            }
            5 => {
                let end = (i + 1 + r.below(8)).min(v.len());
                v[i..end].fill(0);
            }
            6 => {
                let j = r.below(v.len());
                v.swap(i, j);
            }
            _ => {
                // Overwrite a little-endian u32 with an interesting value.
                let vals = [0u32, 1, 0x7FFF_FFFF, 0xFFFF_FFFF, 0x8000_0000, 0xFFFF_FFF0];
                let x = vals[r.below(vals.len())].to_le_bytes();
                for (k, b) in x.iter().enumerate() {
                    if i + k < v.len() {
                        v[i + k] = *b;
                    }
                }
            }
        }
    }
    v
}

const ROUNDS: usize = 1500;

fn each(seeds: &[Vec<u8>], mut f: impl FnMut(&[u8])) {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for s in seeds {
        f(s);
        for _ in 0..ROUNDS {
            f(&mutate(s, &mut r));
        }
    }
    for _ in 0..ROUNDS {
        let n = r.below(400);
        let b: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
        f(&b);
    }
}

fn zips() -> Vec<Vec<u8>> {
    let files = vec![
        ("a.txt", b"hello".to_vec()),
        ("dir/b.bin", pseudo_random(1, 3000)),
        ("dir/c.txt", compressible(2, 5000)),
    ];
    vec![zip_stored(&files), zip_deflate(&files), zip64(&files)]
}

fn tail(z: &[u8]) -> Vec<u8> {
    z[z.len().saturating_sub(1200)..].to_vec()
}

fn peak_kib() -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()
}

#[test]
fn name_and_format_sniffers_survive_garbage() {
    let seeds: Vec<Vec<u8>> = ["a/b.txt", "../x", "C:\\x", "a\0b", "CON", "a//b/./c", "é/ü"]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
    each(&seeds, |b| {
        let s = String::from_utf8_lossy(b);
        let _ = sanitize_entry_path(&s);
        let _ = sanitize_entry_path_with(&s, true);
        let _ = zs_core::sniff(b);
    });
}

#[test]
fn zip_parsers_survive_garbage() {
    let zs = zips();
    let tails: Vec<Vec<u8>> = zs.iter().map(|z| tail(z)).collect();
    each(&tails, |b| {
        let _ = find_eocd(b);
        let _ = parse_zip64_eocd(b);
    });
    // Central directories with a claimed entry count that may or may not match.
    let mut cds = Vec::new();
    for z in &zs {
        if let Ok((pos, e)) = find_eocd(&tail(z)) {
            let _ = pos;
            let start = e.cd_offset as usize;
            if start < z.len() {
                cds.push(z[start..].to_vec());
            }
        }
    }
    let cfg = Config {
        max_entries: 1000,
        ..Config::default()
    };
    let mut r = Rng(7);
    each(&cds, |b| {
        let n = [0u64, 1, 3, 4, 100_000][r.below(5)];
        let _ = parse_central(b, n, &cfg);
    });
    each(&zs, |b| {
        for name in [&b"a.txt"[..], b"dir/b.bin", b""] {
            let _ = read_local_header(&mut Cursor::new(b), name);
        }
    });
}

#[test]
fn xz_and_zstd_index_parsers_survive_garbage() {
    let data = compressible(3, 200_000);
    let xz = xz_multiblock(&data, 50_000);
    let mut head = [0u8; 12];
    head.copy_from_slice(&xz[..12]);
    let tails = vec![xz[xz.len().saturating_sub(600)..].to_vec()];
    each(&tails, |b| {
        let _ = parse_layout(b, xz.len() as u64, &head);
        let _ = parse_layout(b, b.len() as u64, &head);
        let _ = parse_layout(b, u64::MAX, &head);
    });
    let zst = zstd_seekable(&data, 40_000, true);
    let tails = vec![zst[zst.len().saturating_sub(400)..].to_vec()];
    each(&tails, |b| {
        let _ = parse_table(b, zst.len() as u64);
        let _ = parse_table(b, b.len() as u64);
        let _ = parse_table(b, u64::MAX);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_7z_plan_parser_survives_garbage() {
    let a = sevenz(
        &[
            Item::File("a.txt", b"hello".to_vec()),
            Item::File("d/b.bin", pseudo_random(5, 4000)),
            Item::Dir("d"),
        ],
        1,
        lzma2(),
    );
    let mut r = Rng(99);
    let mut inputs = vec![a.clone()];
    for _ in 0..600 {
        inputs.push(mutate(&a, &mut r));
    }
    for _ in 0..200 {
        let n = r.below(300);
        inputs.push((0..n).map(|_| r.next() as u8).collect());
    }
    // Keep the signature intact for some inputs so the header parser is reached.
    for _ in 0..600 {
        let mut m = mutate(&a, &mut r);
        if m.len() >= 6 {
            m[..6].copy_from_slice(&a[..6]);
        }
        inputs.push(m);
    }
    let cfg = Config {
        max_entries: 1000,
        ..Config::default()
    };
    for input in inputs {
        let src: Arc<dyn RangeSource> = Arc::new(MemSource::new(input));
        let cfg = cfg.clone();
        let handle = tokio::runtime::Handle::current();
        let r = tokio::task::spawn_blocking(move || read_archive(src, handle, &cfg, None))
            .await
            .expect("the parser must not panic");
        let _ = r;
    }
}

#[test]
fn memory_stayed_small() {
    // VmHWM is process-wide, so this covers whichever of the tests above ran before it.
    if let Some(k) = peak_kib() {
        assert!(k < 1024 * 1024, "peak RSS {k} KiB");
    }
}

/// Writes seed corpora for the libFuzzer targets in `fuzz/` (run by the nightly workflow):
/// `FUZZ_SEED_DIR=fuzz/corpus cargo test -p zs-cli --test robust -- --ignored write_fuzz_seeds`.
#[test]
#[ignore = "writes files; used by the nightly fuzz workflow"]
fn write_fuzz_seeds() {
    let Some(dir) = std::env::var_os("FUZZ_SEED_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let put = |target: &str, name: &str, bytes: &[u8]| {
        let d = dir.join(target);
        std::fs::create_dir_all(&d).expect("corpus dir");
        std::fs::write(d.join(name), bytes).expect("seed");
    };
    for (i, z) in zips().iter().enumerate() {
        put("find_eocd", &format!("zip{i}"), &tail(z));
        put("read_local_header", &format!("zip{i}"), z);
        if let Ok((_, e)) = find_eocd(&tail(z)) {
            let mut cd = 3u16.to_le_bytes().to_vec();
            cd.extend_from_slice(&z[(e.cd_offset as usize).min(z.len())..]);
            put("parse_central", &format!("zip{i}"), &cd);
        }
    }
    for (i, n) in ["a/b.txt", "../x", "C:\\x", "a\0b", "CON", "é/ü"]
        .iter()
        .enumerate()
    {
        put("sanitize_entry_path", &format!("n{i}"), n.as_bytes());
    }
    for (i, h) in [
        &b"PK\x03\x04"[..],
        b"\x1f\x8b\x08",
        b"\x28\xb5\x2f\xfd",
        b"\xfd7zXZ\x00",
        b"7z\xbc\xaf\x27\x1c",
        b"Rar!\x1a\x07\x01\x00",
        b"Rar!\x1a\x07\x00",
    ]
    .iter()
    .enumerate()
    {
        put("sniff", &format!("h{i}"), h);
    }
    let data = compressible(3, 200_000);
    let xz = xz_multiblock(&data, 50_000);
    let mut x = xz[..12].to_vec();
    x.extend_from_slice(&(xz.len() as u64).to_le_bytes());
    x.extend_from_slice(&xz[xz.len().saturating_sub(600)..]);
    put("xz_index", "multi", &x);
    let zst = zstd_seekable(&data, 40_000, true);
    let mut t = (zst.len() as u64).to_le_bytes().to_vec();
    t.extend_from_slice(&zst[zst.len().saturating_sub(400)..]);
    put("zstd_table", "seekable", &t);
    let a = sevenz(
        &[Item::File("a.txt", b"hello".to_vec()), Item::Dir("d")],
        1,
        lzma2(),
    );
    put("sevenz_plan", "small", &a);
}
