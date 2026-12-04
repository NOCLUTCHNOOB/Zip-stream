//! xz container structure: reading the index of a single-stream file and decoding one block
//! on its own, so independent blocks can be decoded in parallel.
//!
//! Layout of a stream: 12-byte header, blocks (each padded to a multiple of 4 bytes), the
//! index, a 12-byte footer. The footer says how long the index is; the index lists every
//! block's unpadded size and uncompressed size.

use std::io::Read;

use zs_core::{Error, Result};

pub const HEADER_LEN: u64 = 12;
pub const FOOTER_LEN: u64 = 12;
const FOOTER_MAGIC: [u8; 2] = *b"YZ";
const HEADER_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0];
/// Largest block (compressed or uncompressed) we are willing to hold in memory.
pub const MAX_BLOCK: u64 = 64 * 1024 * 1024;
/// Largest index we will fetch and parse.
pub const MAX_INDEX: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XzBlock {
    /// Offset of the block in the file.
    pub offset: u64,
    /// Block header + compressed data + check, without padding (as the index stores it).
    pub unpadded_size: u64,
    /// Bytes the block occupies in the file (`unpadded_size` rounded up to a multiple of 4).
    pub compressed_len: u64,
    pub uncompressed_len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XzLayout {
    pub header: [u8; 12],
    pub blocks: Vec<XzBlock>,
    /// Offset where the blocks end and the index begins.
    pub blocks_end: u64,
}

fn corrupt(msg: &str) -> Error {
    Error::Corrupt(format!("xz index: {msg}"))
}

fn round4(n: u64) -> u64 {
    n.div_ceil(4) * 4
}

fn crc(bytes: &[u8]) -> u32 {
    crc32fast::hash(bytes)
}

/// Reads a variable-length integer: 7 bits per byte, high bit means more, at most 9 bytes,
/// no redundant trailing zero byte. Returns the value and the bytes used.
pub fn read_vli(b: &[u8]) -> Result<(u64, usize)> {
    let mut v = 0u64;
    for (i, &byte) in b.iter().take(9).enumerate() {
        v |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            if byte == 0 && i > 0 {
                return Err(corrupt("non-minimal integer"));
            }
            return Ok((v, i + 1));
        }
    }
    Err(corrupt("integer too long or cut off"))
}

pub fn write_vli(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// From the last 12 bytes of the file: validates the footer and returns how many bytes from
/// the end of the file hold the index plus footer (so how large a tail to fetch).
pub fn tail_len_needed(last12: &[u8]) -> Result<u64> {
    let f = footer(last12)?;
    Ok(f.index_size + FOOTER_LEN)
}

struct Footer {
    index_size: u64,
    flags: [u8; 2],
}

fn footer(last12: &[u8]) -> Result<Footer> {
    let f: &[u8; 12] = last12
        .get(last12.len().wrapping_sub(12)..)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| corrupt("file shorter than a footer"))?;
    if f[10..12] != FOOTER_MAGIC {
        return Err(corrupt("footer magic missing"));
    }
    let stored = u32::from_le_bytes([f[0], f[1], f[2], f[3]]);
    if stored != crc(&f[4..10]) {
        return Err(corrupt("footer checksum mismatch"));
    }
    let backward = u64::from(u32::from_le_bytes([f[4], f[5], f[6], f[7]]));
    let index_size = (backward + 1) * 4;
    if index_size > MAX_INDEX {
        return Err(Error::Unsupported("xz index larger than 16 MiB".into()));
    }
    Ok(Footer {
        index_size,
        flags: [f[8], f[9]],
    })
}

fn check_header(h: &[u8; 12]) -> Result<[u8; 2]> {
    if h[..6] != HEADER_MAGIC {
        return Err(corrupt("stream header magic missing"));
    }
    let stored = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
    if stored != crc(&h[6..8]) {
        return Err(corrupt("stream header checksum mismatch"));
    }
    Ok([h[6], h[7]])
}

/// Parses the index of a single-stream file. `tail` must end with the file's footer and hold
/// the whole index (see `tail_len_needed`); `header` is the file's first 12 bytes.
///
/// Fails with `Unsupported` for files made of several streams or with stream padding (they
/// decode sequentially) and `Corrupt` for malformed structure.
pub fn parse_layout(tail: &[u8], total_len: u64, header: &[u8; 12]) -> Result<XzLayout> {
    let hflags = check_header(header)?;
    let f = footer(tail)?;
    if hflags != f.flags {
        return Err(corrupt("header and footer flags differ"));
    }
    let footer_start = tail.len() - FOOTER_LEN as usize;
    let index_start = footer_start
        .checked_sub(f.index_size as usize)
        .ok_or_else(|| corrupt("tail too short for the index"))?;
    let index = &tail[index_start..footer_start];
    let (body, crc_bytes) = index.split_at(index.len() - 4);
    if u32::from_le_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]) != crc(body) {
        return Err(corrupt("index checksum mismatch"));
    }
    if body.first() != Some(&0) {
        return Err(corrupt("index indicator missing"));
    }
    let mut pos = 1usize;
    let (count, n) = read_vli(&body[pos..])?;
    pos += n;
    // Every record takes at least two bytes: refuse absurd counts before allocating.
    if count > (body.len() as u64) / 2 {
        return Err(corrupt("record count does not fit the index"));
    }
    let mut blocks = Vec::with_capacity(count as usize);
    let mut offset = HEADER_LEN;
    for _ in 0..count {
        let (unpadded, n) = read_vli(&body[pos..])?;
        pos += n;
        let (uncompressed, n) = read_vli(&body[pos..])?;
        pos += n;
        if !(5..=(1 << 62)).contains(&unpadded) || uncompressed > (1 << 62) {
            return Err(corrupt("implausible block size"));
        }
        let padded = round4(unpadded);
        blocks.push(XzBlock {
            offset,
            unpadded_size: unpadded,
            compressed_len: padded,
            uncompressed_len: uncompressed,
        });
        offset = offset
            .checked_add(padded)
            .ok_or_else(|| corrupt("offset overflow"))?;
    }
    if round4(pos as u64) != body.len() as u64 || body[pos..].iter().any(|&b| b != 0) {
        return Err(corrupt("index padding wrong"));
    }
    let blocks_end = offset;
    let expected_total = blocks_end + f.index_size + FOOTER_LEN;
    if expected_total != total_len {
        return Err(Error::Unsupported(
            "xz file is not a single stream (several streams or padding)".into(),
        ));
    }
    Ok(XzLayout {
        header: *header,
        blocks,
        blocks_end,
    })
}

/// Decodes one block on its own by wrapping it into a minimal complete stream: the original
/// header, the block bytes, a one-record index and a footer.
pub fn decode_block(header: &[u8; 12], bytes: &[u8], b: &XzBlock) -> Result<Vec<u8>> {
    if bytes.len() as u64 != b.compressed_len {
        return Err(corrupt("block length differs from the index"));
    }
    if b.uncompressed_len > MAX_BLOCK {
        return Err(Error::LimitExceeded(format!(
            "xz block of {} bytes is over the {} byte cap",
            b.uncompressed_len, MAX_BLOCK
        )));
    }
    let mut index = vec![0u8];
    write_vli(1, &mut index);
    write_vli(b.unpadded_size, &mut index);
    write_vli(b.uncompressed_len, &mut index);
    while index.len() % 4 != 0 {
        index.push(0);
    }
    let c = crc(&index);
    index.extend_from_slice(&c.to_le_bytes());
    let backward = (index.len() as u32 / 4) - 1;
    let mut tail_fields = Vec::with_capacity(6);
    tail_fields.extend_from_slice(&backward.to_le_bytes());
    tail_fields.extend_from_slice(&header[6..8]);

    let mut stream = Vec::with_capacity(bytes.len() + index.len() + 24);
    stream.extend_from_slice(header);
    stream.extend_from_slice(bytes);
    stream.extend_from_slice(&index);
    stream.extend_from_slice(&crc(&tail_fields).to_le_bytes());
    stream.extend_from_slice(&tail_fields);
    stream.extend_from_slice(&FOOTER_MAGIC);

    let mut out = Vec::with_capacity(b.uncompressed_len as usize);
    liblzma::read::XzDecoder::new(&stream[..])
        .take(b.uncompressed_len + 1)
        .read_to_end(&mut out)
        .map_err(|e| Error::Corrupt(format!("xz block: {e}")))?;
    if out.len() as u64 != b.uncompressed_len {
        return Err(Error::Corrupt(format!(
            "xz block decoded to {} bytes, index says {}",
            out.len(),
            b.uncompressed_len
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zs_testkit::fixtures::{compressible, pseudo_random, xz, xz_multiblock};

    fn layout_of(file: &[u8]) -> Result<XzLayout> {
        let need = tail_len_needed(file)? as usize;
        let header: [u8; 12] = file[..12].try_into().unwrap();
        parse_layout(&file[file.len() - need..], file.len() as u64, &header)
    }

    fn sample() -> Vec<u8> {
        let mut d = compressible(1, 300_000);
        d.extend(pseudo_random(2, 120_000));
        d.extend(compressible(3, 80_000));
        d
    }

    #[test]
    fn vli_round_trips_and_rejects_bad_input() {
        for v in [
            0u64,
            1,
            127,
            128,
            16_383,
            16_384,
            u32::MAX as u64,
            (1 << 62) + 5,
        ] {
            let mut b = Vec::new();
            write_vli(v, &mut b);
            assert_eq!(read_vli(&b).unwrap(), (v, b.len()), "{v}");
        }
        assert!(read_vli(&[0x80]).is_err(), "cut off");
        assert!(read_vli(&[0x80, 0x00]).is_err(), "non-minimal");
        assert!(read_vli(&[0xFF; 10]).is_err(), "too long");
        assert!(read_vli(&[]).is_err());
    }

    #[test]
    fn a_single_block_file_has_one_block() {
        let f = xz(&sample());
        let l = layout_of(&f).unwrap();
        assert_eq!(l.blocks.len(), 1);
        assert_eq!(l.blocks[0].uncompressed_len, sample().len() as u64);
        assert_eq!(l.blocks[0].offset, 12);
    }

    #[test]
    fn a_multiblock_file_lists_tiling_blocks_that_decode_to_the_right_slices() {
        let data = sample();
        let f = xz_multiblock(&data, 100_000);
        let l = layout_of(&f).unwrap();
        assert!(l.blocks.len() >= 5, "{} blocks", l.blocks.len());
        let mut pos = 12;
        let mut at = 0usize;
        for b in &l.blocks {
            assert_eq!(b.offset, pos, "blocks must tile");
            pos += b.compressed_len;
            let bytes = &f[b.offset as usize..(b.offset + b.compressed_len) as usize];
            let out = decode_block(&l.header, bytes, b).unwrap();
            assert_eq!(out, &data[at..at + out.len()]);
            at += out.len();
        }
        assert_eq!(at, data.len());
        assert_eq!(pos, l.blocks_end);
    }

    #[test]
    fn a_damaged_block_is_corrupt_and_a_wrong_length_is_refused() {
        let data = sample();
        let f = xz_multiblock(&data, 100_000);
        let l = layout_of(&f).unwrap();
        let b = l.blocks[1];
        let mut bytes = f[b.offset as usize..(b.offset + b.compressed_len) as usize].to_vec();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        assert!(matches!(
            decode_block(&l.header, &bytes, &b),
            Err(Error::Corrupt(_))
        ));
        assert!(decode_block(&l.header, &bytes[..bytes.len() - 4], &b).is_err());
        let mut lie = b;
        lie.uncompressed_len += 1;
        let good = &f[b.offset as usize..(b.offset + b.compressed_len) as usize];
        assert!(decode_block(&l.header, good, &lie).is_err());
        let mut big = b;
        big.uncompressed_len = MAX_BLOCK + 1;
        assert!(matches!(
            decode_block(&l.header, good, &big),
            Err(Error::LimitExceeded(_))
        ));
    }

    #[test]
    fn malformed_footers_and_indexes_are_rejected() {
        let f = xz_multiblock(&sample(), 100_000);
        let n = f.len();
        let header: [u8; 12] = f[..12].try_into().unwrap();
        let need = tail_len_needed(&f).unwrap() as usize;

        let mut bad = f.clone();
        bad[n - 1] = b'X'; // footer magic
        assert!(tail_len_needed(&bad).is_err());
        let mut bad = f.clone();
        bad[n - 9] ^= 1; // backward size: footer CRC no longer matches
        assert!(tail_len_needed(&bad).is_err());
        let mut bad = f.clone();
        bad[n - need + 3] ^= 1; // inside the index: index CRC
        assert!(layout_of(&bad).is_err());
        // A tail that does not reach back to the start of the index.
        assert!(parse_layout(&f[n - 12..], n as u64, &header).is_err());
        // Header damaged.
        let mut h = header;
        h[7] ^= 1;
        assert!(parse_layout(&f[n - need..], n as u64, &h).is_err());
        // Wrong total length (the blocks plus index do not add up).
        assert!(parse_layout(&f[n - need..], n as u64 + 4, &header).is_err());
        assert!(tail_len_needed(&f[..5]).is_err());
    }

    #[test]
    fn concatenated_streams_are_unsupported_not_corrupt() {
        let mut f = xz(b"one");
        f.extend(xz(b"two"));
        assert!(matches!(layout_of(&f), Err(Error::Unsupported(_))));
    }
}
