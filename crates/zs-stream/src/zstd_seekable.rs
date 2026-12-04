//! The zstd "seekable format": independent frames followed by a skippable frame holding a
//! table of their sizes. Plain multi-frame `.zst` files have no table and stay sequential.

use std::io::Read;

use zs_core::{Error, Result};

const SEEKABLE_MAGIC: u32 = 0x8F92_EAB1;
const SKIPPABLE_MAGIC: u32 = 0x184D_2A5E;
pub const FOOTER_LEN: u64 = 9;
const SKIPPABLE_HEADER: u64 = 8;
pub const MAX_FRAME: u64 = 64 * 1024 * 1024;
pub const MAX_TABLE: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZstdFrame {
    pub offset: u64,
    pub compressed_len: u64,
    pub decompressed_len: u64,
}

fn bad(msg: &str) -> Error {
    Error::Corrupt(format!("zstd seekable table: {msg}"))
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

struct Footer {
    frames: u64,
    entry_len: u64,
}

fn footer(last9: &[u8]) -> Result<Footer> {
    let f = last9
        .get(last9.len().wrapping_sub(9)..)
        .filter(|s| s.len() == 9)
        .ok_or_else(|| bad("file shorter than a footer"))?;
    if u32le(&f[5..9]) != SEEKABLE_MAGIC {
        return Err(bad("not a seekable file"));
    }
    if f[4] & 0x7C != 0 {
        return Err(bad("reserved descriptor bits set"));
    }
    Ok(Footer {
        frames: u64::from(u32le(&f[0..4])),
        entry_len: if f[4] & 0x80 != 0 { 12 } else { 8 },
    })
}

/// From the last 9 bytes: how many bytes from the end of the file hold the whole table
/// (skippable header + entries + footer).
pub fn tail_len_needed(last9: &[u8]) -> Result<u64> {
    let f = footer(last9)?;
    let len = SKIPPABLE_HEADER + f.frames * f.entry_len + FOOTER_LEN;
    if len > MAX_TABLE {
        return Err(Error::Unsupported(
            "seekable table larger than 16 MiB".into(),
        ));
    }
    Ok(len)
}

/// Parses the table from `tail` (which must hold all of it) of a file of `total_len` bytes.
pub fn parse_table(tail: &[u8], total_len: u64) -> Result<Vec<ZstdFrame>> {
    let f = footer(tail)?;
    let need = tail_len_needed(tail)? as usize;
    let table = tail
        .get(tail.len().wrapping_sub(need)..)
        .filter(|t| t.len() == need)
        .ok_or_else(|| bad("tail too short for the table"))?;
    if u32le(&table[0..4]) != SKIPPABLE_MAGIC
        || u64::from(u32le(&table[4..8])) != need as u64 - SKIPPABLE_HEADER
    {
        return Err(bad("skippable frame header wrong"));
    }
    let mut frames = Vec::with_capacity(f.frames as usize);
    let mut offset = 0u64;
    for i in 0..f.frames as usize {
        let e = &table[8 + i * f.entry_len as usize..];
        let (c, d) = (u64::from(u32le(&e[0..4])), u64::from(u32le(&e[4..8])));
        frames.push(ZstdFrame {
            offset,
            compressed_len: c,
            decompressed_len: d,
        });
        offset += c;
    }
    if offset + need as u64 != total_len {
        return Err(bad("frame sizes do not add up to the file size"));
    }
    Ok(frames)
}

pub fn decode_frame(bytes: &[u8], f: &ZstdFrame) -> Result<Vec<u8>> {
    if bytes.len() as u64 != f.compressed_len {
        return Err(bad("frame length differs from the table"));
    }
    if f.decompressed_len > MAX_FRAME {
        return Err(Error::LimitExceeded(format!(
            "zstd frame of {} bytes is over the {} byte cap",
            f.decompressed_len, MAX_FRAME
        )));
    }
    let dec = zstd::stream::read::Decoder::new(bytes)
        .map_err(|e| Error::Corrupt(format!("zstd frame: {e}")))?;
    let mut out = Vec::with_capacity(f.decompressed_len as usize);
    dec.take(f.decompressed_len + 1)
        .read_to_end(&mut out)
        .map_err(|e| Error::Corrupt(format!("zstd frame: {e}")))?;
    if out.len() as u64 != f.decompressed_len {
        return Err(Error::Corrupt(format!(
            "zstd frame decoded to {} bytes, table says {}",
            out.len(),
            f.decompressed_len
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zs_testkit::fixtures::{compressible, zstd_bytes, zstd_seekable};

    fn data() -> Vec<u8> {
        compressible(5, 350_000)
    }

    #[test]
    fn table_lists_frames_that_decode_to_the_right_slices() {
        let d = data();
        let f = zstd_seekable(&d, 100_000, false);
        let need = tail_len_needed(&f).unwrap() as usize;
        let frames = parse_table(&f[f.len() - need..], f.len() as u64).unwrap();
        assert_eq!(frames.len(), 4);
        let mut at = 0usize;
        for fr in &frames {
            let b = &f[fr.offset as usize..(fr.offset + fr.compressed_len) as usize];
            let out = decode_frame(b, fr).unwrap();
            assert_eq!(out, &d[at..at + out.len()]);
            at += out.len();
        }
        assert_eq!(at, d.len());
    }

    #[test]
    fn checksum_entries_are_twelve_bytes() {
        let d = data();
        let f = zstd_seekable(&d, 100_000, true);
        let need = tail_len_needed(&f).unwrap() as usize;
        assert_eq!(need, 8 + 4 * 12 + 9);
        assert_eq!(
            parse_table(&f[f.len() - need..], f.len() as u64)
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn a_plain_multi_frame_file_is_not_seekable() {
        let mut f = zstd_bytes(b"abc");
        f.extend(zstd_bytes(b"def"));
        assert!(tail_len_needed(&f).is_err());
    }

    #[test]
    fn damaged_tables_and_frames_are_rejected() {
        let d = data();
        let f = zstd_seekable(&d, 100_000, false);
        let n = f.len();
        let need = tail_len_needed(&f).unwrap() as usize;
        // Sizes that do not add up.
        assert!(parse_table(&f[n - need..], n as u64 + 1).is_err());
        // Wrong skippable magic.
        let mut bad = f.clone();
        bad[n - need] ^= 1;
        assert!(parse_table(&bad[n - need..], n as u64).is_err());
        // A tail that is too short.
        assert!(parse_table(&f[n - 9..], n as u64).is_err());
        // Reserved descriptor bits.
        let mut bad = f.clone();
        bad[n - 5] |= 0x04;
        assert!(tail_len_needed(&bad).is_err());
        // A damaged frame and a lying table.
        let frames = parse_table(&f[n - need..], n as u64).unwrap();
        let fr = frames[1];
        let mut b = f[fr.offset as usize..(fr.offset + fr.compressed_len) as usize].to_vec();
        let mid = b.len() / 2;
        b[mid] ^= 0xFF;
        assert!(decode_frame(&b, &fr).is_err());
        let good = &f[fr.offset as usize..(fr.offset + fr.compressed_len) as usize];
        let mut lie = fr;
        lie.decompressed_len -= 1;
        assert!(decode_frame(good, &lie).is_err());
        let mut big = fr;
        big.decompressed_len = MAX_FRAME + 1;
        assert!(matches!(
            decode_frame(good, &big),
            Err(Error::LimitExceeded(_))
        ));
    }
}
