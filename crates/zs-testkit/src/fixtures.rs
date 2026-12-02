//! Deterministic data and archive builders. No external randomness, no committed blobs.

use std::io::{Cursor, Write};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Incompressible-looking bytes from an xorshift64* generator.
pub fn pseudo_random(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Highly compressible text-like bytes, varied by `seed`.
pub fn compressible(seed: u64, len: usize) -> Vec<u8> {
    const WORDS: [&str; 8] = [
        "alpha ", "bravo ", "charlie ", "delta ", "echo ", "foxtrot ", "golf ", "hotel ",
    ];
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        out.extend_from_slice(WORDS[(x % 8) as usize].as_bytes());
    }
    out.truncate(len);
    out
}

fn build_zip(
    entries: &[(&str, Vec<u8>)],
    method_for: impl Fn(usize) -> CompressionMethod,
    large_file: bool,
) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (i, (name, data)) in entries.iter().enumerate() {
        let opts = SimpleFileOptions::default()
            .compression_method(method_for(i))
            .large_file(large_file);
        // Writes into a Vec cannot fail; a failure here means a bug in the fixture inputs.
        if name.ends_with('/') {
            zip.add_directory(*name, opts)
                .expect("fixture: add_directory");
        } else {
            zip.start_file(*name, opts).expect("fixture: start_file");
            zip.write_all(data).expect("fixture: write_all");
        }
    }
    zip.finish().expect("fixture: finish").into_inner()
}

/// Zip with every file deflated. Names ending in `/` become directory entries.
pub fn zip_deflate(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    build_zip(entries, |_| CompressionMethod::Deflated, false)
}

/// Zip with every file stored (no compression).
pub fn zip_stored(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    build_zip(entries, |_| CompressionMethod::Stored, false)
}

/// Zip alternating stored (even index) and deflated (odd index) entries.
pub fn zip_mixed(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    build_zip(
        entries,
        |i| {
            if i % 2 == 0 {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            }
        },
        false,
    )
}

/// Zip whose entries all carry Zip64 extra fields (`large_file(true)`), deflated.
pub fn zip64(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    build_zip(entries, |_| CompressionMethod::Deflated, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn sample() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("dir/", Vec::new()),
            ("dir/a.txt", compressible(1, 5000)),
            ("b.bin", pseudo_random(2, 3000)),
            ("empty", Vec::new()),
        ]
    }

    fn read_back(bytes: Vec<u8>) -> Vec<(String, Vec<u8>)> {
        let mut ar = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut out = Vec::new();
        for i in 0..ar.len() {
            let mut f = ar.by_index(i).unwrap();
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            out.push((f.name().unwrap().to_string(), buf));
        }
        out
    }

    #[test]
    fn generators_are_deterministic_and_sized() {
        assert_eq!(pseudo_random(5, 1000), pseudo_random(5, 1000));
        assert_ne!(pseudo_random(5, 1000), pseudo_random(6, 1000));
        assert_eq!(pseudo_random(5, 13).len(), 13);
        assert_eq!(compressible(5, 999).len(), 999);
        assert_eq!(compressible(5, 100), compressible(5, 100));
        assert!(pseudo_random(1, 0).is_empty());
    }

    #[test]
    fn every_zip_builder_round_trips() {
        let entries = sample();
        for bytes in [
            zip_deflate(&entries),
            zip_stored(&entries),
            zip_mixed(&entries),
            zip64(&entries),
        ] {
            let got = read_back(bytes);
            assert_eq!(got.len(), entries.len());
            for ((n, d), (gn, gd)) in entries.iter().zip(got.iter()) {
                assert_eq!(n, gn);
                assert_eq!(d, gd);
            }
        }
    }

    #[test]
    fn stored_zip_is_bigger_than_deflated_for_compressible_data() {
        let entries = vec![("a", compressible(3, 100_000))];
        assert!(zip_stored(&entries).len() > zip_deflate(&entries).len());
    }
}
