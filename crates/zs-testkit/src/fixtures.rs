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

/// Zip with every file Zstandard-compressed (method 93).
pub fn zip_zstd(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    build_zip(entries, |_| CompressionMethod::Zstd, false)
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

/// One entry of a tar fixture.
pub enum TarItem<'a> {
    File(&'a str, Vec<u8>),
    Dir(&'a str),
    Symlink(&'a str, &'a str),
}

/// Plain (uncompressed) tar. Long names use GNU long-name headers; the `tar` crate chooses.
pub fn tar(items: &[TarItem<'_>]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for it in items {
        match it {
            TarItem::File(name, data) => {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                h.set_mtime(1_700_000_000);
                b.append_data(&mut h, name, data.as_slice())
                    .expect("fixture: tar file");
            }
            TarItem::Dir(name) => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(0o755);
                h.set_mtime(1_700_000_000);
                b.append_data(&mut h, name, std::io::empty())
                    .expect("fixture: tar dir");
            }
            TarItem::Symlink(name, target) => {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_size(0);
                h.set_mode(0o777);
                b.append_link(&mut h, name, target)
                    .expect("fixture: tar link");
            }
        }
    }
    b.into_inner().expect("fixture: tar finish")
}

/// A tar whose single file has exactly this raw name (the `tar` crate refuses `..` and
/// absolute names, so the header is written by hand).
pub fn tar_raw_name(name: &[u8], data: &[u8]) -> Vec<u8> {
    let mut h = tar::Header::new_gnu();
    h.as_old_mut().name[..name.len()].copy_from_slice(name);
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    h.set_entry_type(tar::EntryType::Regular);
    h.set_cksum();
    let mut b = tar::Builder::new(Vec::new());
    b.append(&h, data).expect("fixture: tar raw");
    b.into_inner().expect("fixture: tar finish")
}

pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).expect("fixture: gzip write");
    e.finish().expect("fixture: gzip finish")
}

pub fn zstd_bytes(data: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(data, 3).expect("fixture: zstd")
}

pub fn tar_gz(items: &[TarItem<'_>]) -> Vec<u8> {
    gzip(&tar(items))
}

pub fn tar_zst(items: &[TarItem<'_>]) -> Vec<u8> {
    zstd_bytes(&tar(items))
}

/// `n` zero bytes gzip-compressed without holding them all in memory.
pub fn gzip_zeros(n: u64) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    let chunk = vec![0u8; 1 << 20];
    let mut left = n;
    while left > 0 {
        let k = left.min(chunk.len() as u64) as usize;
        e.write_all(&chunk[..k]).expect("fixture: gzip zeros");
        left -= k as u64;
    }
    e.finish().expect("fixture: gzip finish")
}

/// Zip written the way a streaming producer does: every entry has its sizes and CRC in a
/// trailing data descriptor (flag bit 3), and the local header says zero. Written by hand so
/// the bytes are identical on every host (the `zip` crate's streaming writer needs a seek
/// that fails on Windows).
pub fn zip_streamed(entries: &[(&str, Vec<u8>)], deflate: bool) -> Vec<u8> {
    fn u16le(v: &mut Vec<u8>, n: u16) {
        v.extend_from_slice(&n.to_le_bytes());
    }
    fn u32le(v: &mut Vec<u8>, n: u32) {
        v.extend_from_slice(&n.to_le_bytes());
    }
    let method: u16 = if deflate { 8 } else { 0 };
    const DOS_DATE_1980_01_01: u16 = (1 << 5) | 1;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(data);
        let body = if deflate {
            let mut e =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(data).expect("fixture: deflate write");
            e.finish().expect("fixture: deflate finish")
        } else {
            data.clone()
        };
        // Local file header, sizes and CRC left at zero.
        u32le(&mut out, 0x0403_4b50);
        u16le(&mut out, 20);
        u16le(&mut out, 0x0008);
        u16le(&mut out, method);
        u16le(&mut out, 0);
        u16le(&mut out, DOS_DATE_1980_01_01);
        u32le(&mut out, 0);
        u32le(&mut out, 0);
        u32le(&mut out, 0);
        u16le(&mut out, name.len() as u16);
        u16le(&mut out, 0);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&body);
        // Data descriptor.
        u32le(&mut out, 0x0807_4b50);
        u32le(&mut out, crc);
        u32le(&mut out, body.len() as u32);
        u32le(&mut out, data.len() as u32);
        // Central directory entry carries the real values.
        u32le(&mut central, 0x0201_4b50);
        u16le(&mut central, 20);
        u16le(&mut central, 20);
        u16le(&mut central, 0x0008);
        u16le(&mut central, method);
        u16le(&mut central, 0);
        u16le(&mut central, DOS_DATE_1980_01_01);
        u32le(&mut central, crc);
        u32le(&mut central, body.len() as u32);
        u32le(&mut central, data.len() as u32);
        u16le(&mut central, name.len() as u16);
        u16le(&mut central, 0);
        u16le(&mut central, 0);
        u16le(&mut central, 0);
        u16le(&mut central, 0);
        u32le(&mut central, 0o100_644 << 16);
        u32le(&mut central, offset);
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    let cd_len = central.len() as u32;
    out.extend_from_slice(&central);
    u32le(&mut out, 0x0605_4b50);
    u16le(&mut out, 0);
    u16le(&mut out, 0);
    u16le(&mut out, entries.len() as u16);
    u16le(&mut out, entries.len() as u16);
    u32le(&mut out, cd_len);
    u32le(&mut out, cd_offset);
    u16le(&mut out, 0);
    out
}

/// Single-block xz (what `xz -6` makes for any input read in one go).
pub fn xz(data: &[u8]) -> Vec<u8> {
    let mut e = liblzma::write::XzEncoder::new(Vec::new(), 6);
    e.write_all(data).expect("fixture: xz write");
    e.finish().expect("fixture: xz finish")
}

/// xz with independent blocks of `block_size` uncompressed bytes (the multithreaded
/// encoder's block mode, like `xz -T4 --block-size=...`).
pub fn xz_multiblock(data: &[u8], block_size: u64) -> Vec<u8> {
    let stream = liblzma::stream::MtStreamBuilder::new()
        .threads(2)
        .block_size(block_size)
        .preset(6)
        .check(liblzma::stream::Check::Crc64)
        .encoder()
        .expect("fixture: xz mt encoder");
    let mut e = liblzma::write::XzEncoder::new_stream(Vec::new(), stream);
    e.write_all(data).expect("fixture: xz write");
    e.finish().expect("fixture: xz finish")
}

pub fn tar_xz(items: &[TarItem<'_>]) -> Vec<u8> {
    xz(&tar(items))
}

pub fn tar_xz_multiblock(items: &[TarItem<'_>], block_size: u64) -> Vec<u8> {
    xz_multiblock(&tar(items), block_size)
}

/// Zstd in the seekable format: independent frames of `frame_size` input bytes plus the
/// skippable-frame table (`checksums` makes the table entries 12 bytes wide; the stored
/// checksum values are not verified by our reader).
pub fn zstd_seekable(data: &[u8], frame_size: usize, checksums: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut table = Vec::new();
    let mut n = 0u32;
    for chunk in data.chunks(frame_size.max(1)) {
        let frame = zstd::stream::encode_all(chunk, 3).expect("fixture: zstd frame");
        table.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        table.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        if checksums {
            table.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(&frame);
        n += 1;
    }
    let body_len = table.len() as u32 + 9;
    out.extend_from_slice(&0x184D_2A5Eu32.to_le_bytes());
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&table);
    out.extend_from_slice(&n.to_le_bytes());
    out.push(if checksums { 0x80 } else { 0 });
    out.extend_from_slice(&0x8F92_EAB1u32.to_le_bytes());
    out
}

pub fn tar_zst_seekable(items: &[TarItem<'_>], frame_size: usize) -> Vec<u8> {
    zstd_seekable(&tar(items), frame_size, false)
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

    #[test]
    fn tar_and_compressed_fixtures_read_back() {
        let items = [
            TarItem::Dir("d/"),
            TarItem::File("d/a.txt", compressible(1, 3000)),
            TarItem::Symlink("link", "d/a.txt"),
        ];
        let t = tar(&items);
        let mut a = tar::Archive::new(&t[..]);
        assert_eq!(a.entries().unwrap().count(), 3);
        let g = tar_gz(&items);
        assert_eq!(&g[..2], &[0x1f, 0x8b]);
        let z = tar_zst(&items);
        assert_eq!(&z[..4], &[0x28, 0xb5, 0x2f, 0xfd]);
        assert_eq!(zstd::stream::decode_all(&z[..]).unwrap(), t);
        assert!(gzip_zeros(10 << 20).len() < 50_000);
        let bad = tar_raw_name(b"../evil", b"x");
        let mut a = tar::Archive::new(&bad[..]);
        let e = a.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(&*e.path_bytes(), b"../evil");
    }

    #[test]
    fn xz_fixtures_decode_and_multiblock_has_several_blocks() {
        use std::io::Read;
        let data = compressible(4, 600_000);
        let single = xz(&data);
        let multi = xz_multiblock(&data, 100_000);
        for x in [&single, &multi] {
            assert_eq!(&x[..6], &[0xFD, b'7', b'z', b'X', b'Z', 0]);
            let mut out = Vec::new();
            liblzma::read::XzDecoder::new(&x[..])
                .read_to_end(&mut out)
                .unwrap();
            assert_eq!(out, data);
        }
        // The footer's backward size is larger when the index lists more blocks.
        let backward =
            |x: &[u8]| u32::from_le_bytes(x[x.len() - 8..x.len() - 4].try_into().unwrap());
        assert!(backward(&multi) > backward(&single));
    }
}
