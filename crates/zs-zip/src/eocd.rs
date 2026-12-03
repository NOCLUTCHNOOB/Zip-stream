//! End-of-central-directory records (classic and Zip64).

use crate::bytes::{slice, u16_le, u32_le, u64_le};
use zs_core::{Error, Result};

pub const EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
pub const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4B, 0x06, 0x07];
pub const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x06, 0x06];
pub const EOCD_LEN: usize = 22;
pub const LOCATOR_LEN: usize = 20;
pub const ZIP64_EOCD_LEN: usize = 56;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Eocd {
    pub disk: u16,
    pub cd_disk: u16,
    pub entries_disk: u16,
    pub entries_total: u16,
    pub cd_size: u32,
    pub cd_offset: u32,
    pub comment_len: u16,
}

impl Eocd {
    /// True when any field holds its "see the Zip64 record" marker.
    pub fn needs_zip64(&self) -> bool {
        self.entries_disk == 0xFFFF
            || self.entries_total == 0xFFFF
            || self.cd_size == 0xFFFF_FFFF
            || self.cd_offset == 0xFFFF_FFFF
    }
}

fn no_eocd() -> Error {
    Error::Corrupt("no end of central directory".into())
}

/// Scans backwards for the EOCD signature. A candidate is accepted only if
/// `pos + 22 + comment_len == tail.len()`, which rejects signatures inside a comment.
/// Returns the position inside `tail` and the parsed record.
pub fn find_eocd(tail: &[u8]) -> Result<(usize, Eocd)> {
    if tail.len() < EOCD_LEN {
        return Err(no_eocd());
    }
    let mut pos = tail.len() - EOCD_LEN;
    loop {
        if slice(tail, pos, 4)? == EOCD_SIG {
            let comment_len = u16_le(tail, pos + 20)?;
            if pos + EOCD_LEN + comment_len as usize == tail.len() {
                let eocd = Eocd {
                    disk: u16_le(tail, pos + 4)?,
                    cd_disk: u16_le(tail, pos + 6)?,
                    entries_disk: u16_le(tail, pos + 8)?,
                    entries_total: u16_le(tail, pos + 10)?,
                    cd_size: u32_le(tail, pos + 12)?,
                    cd_offset: u32_le(tail, pos + 16)?,
                    comment_len,
                };
                return Ok((pos, eocd));
            }
        }
        if pos == 0 {
            return Err(no_eocd());
        }
        pos -= 1;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zip64Locator {
    pub disk: u32,
    /// Absolute offset of the Zip64 EOCD record.
    pub eocd64_offset: u64,
    pub total_disks: u32,
}

/// Looks for the Zip64 locator directly before the EOCD at `eocd_pos`.
pub fn find_zip64_locator(tail: &[u8], eocd_pos: usize) -> Result<Option<Zip64Locator>> {
    let Some(start) = eocd_pos.checked_sub(LOCATOR_LEN) else {
        return Ok(None);
    };
    if slice(tail, start, 4)? != ZIP64_LOCATOR_SIG {
        return Ok(None);
    }
    Ok(Some(Zip64Locator {
        disk: u32_le(tail, start + 4)?,
        eocd64_offset: u64_le(tail, start + 8)?,
        total_disks: u32_le(tail, start + 16)?,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zip64Eocd {
    pub disk: u32,
    pub cd_disk: u32,
    pub entries_disk: u64,
    pub entries_total: u64,
    pub cd_size: u64,
    pub cd_offset: u64,
}

/// Parses a Zip64 EOCD record; `buf` must start at its signature.
pub fn parse_zip64_eocd(buf: &[u8]) -> Result<Zip64Eocd> {
    if slice(buf, 0, 4)? != ZIP64_EOCD_SIG {
        return Err(Error::Corrupt(
            "bad zip64 end of central directory signature".into(),
        ));
    }
    Ok(Zip64Eocd {
        disk: u32_le(buf, 16)?,
        cd_disk: u32_le(buf, 20)?,
        entries_disk: u64_le(buf, 24)?,
        entries_total: u64_le(buf, 32)?,
        cd_size: u64_le(buf, 40)?,
        cd_offset: u64_le(buf, 48)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn eocd_bytes(entries: u16, cd_size: u32, cd_off: u32, comment: &[u8]) -> Vec<u8> {
        let mut v = EOCD_SIG.to_vec();
        v.extend_from_slice(&[0, 0, 0, 0]);
        v.extend_from_slice(&entries.to_le_bytes());
        v.extend_from_slice(&entries.to_le_bytes());
        v.extend_from_slice(&cd_size.to_le_bytes());
        v.extend_from_slice(&cd_off.to_le_bytes());
        v.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        v.extend_from_slice(comment);
        v
    }

    #[test]
    fn finds_plain_eocd() {
        let mut t = vec![9u8; 50];
        t.extend(eocd_bytes(3, 100, 200, b""));
        let (pos, e) = find_eocd(&t).unwrap();
        assert_eq!(pos, 50);
        assert_eq!((e.entries_total, e.cd_size, e.cd_offset), (3, 100, 200));
        assert!(!e.needs_zip64());
    }

    #[test]
    fn finds_eocd_with_comment() {
        let mut t = vec![0u8; 10];
        t.extend(eocd_bytes(1, 5, 6, &[b'c'; 100]));
        let (pos, e) = find_eocd(&t).unwrap();
        assert_eq!(pos, 10);
        assert_eq!(e.comment_len, 100);
    }

    #[test]
    fn fake_signature_in_comment_is_skipped() {
        let mut comment = EOCD_SIG.to_vec();
        comment.extend([0u8; 30]); // its own comment_len field is 0: length check fails
        let mut t = vec![0u8; 10];
        t.extend(eocd_bytes(7, 1, 2, &comment));
        let (pos, e) = find_eocd(&t).unwrap();
        assert_eq!(pos, 10);
        assert_eq!(e.entries_total, 7);
    }

    #[test]
    fn missing_or_short_is_corrupt() {
        assert!(matches!(find_eocd(&[]), Err(Error::Corrupt(_))));
        assert!(matches!(find_eocd(&[0u8; 21]), Err(Error::Corrupt(_))));
        assert!(matches!(find_eocd(&[0u8; 500]), Err(Error::Corrupt(_))));
    }

    #[test]
    fn zip64_markers_detected() {
        let mut t = eocd_bytes(0xFFFF, 0xFFFF_FFFF, 0xFFFF_FFFF, b"");
        let (_, e) = find_eocd(&t).unwrap();
        assert!(e.needs_zip64());
        t = eocd_bytes(1, 0xFFFF_FFFF, 0, b"");
        assert!(find_eocd(&t).unwrap().1.needs_zip64());
    }

    #[test]
    fn locator_and_record_parse() {
        let mut t = vec![1u8; 4];
        t.extend(ZIP64_LOCATOR_SIG);
        t.extend(0u32.to_le_bytes());
        t.extend(1234u64.to_le_bytes());
        t.extend(1u32.to_le_bytes());
        let eocd_pos = t.len();
        t.extend(eocd_bytes(0xFFFF, 0xFFFF_FFFF, 0xFFFF_FFFF, b""));
        let loc = find_zip64_locator(&t, eocd_pos).unwrap().unwrap();
        assert_eq!((loc.disk, loc.eocd64_offset, loc.total_disks), (0, 1234, 1));
        assert!(find_zip64_locator(&t, 3).unwrap().is_none());
        assert!(find_zip64_locator(&t, 4).unwrap().is_none());

        let mut r = ZIP64_EOCD_SIG.to_vec();
        r.extend(44u64.to_le_bytes());
        r.extend([45, 0, 45, 0]);
        r.extend(0u32.to_le_bytes());
        r.extend(0u32.to_le_bytes());
        r.extend(70_000u64.to_le_bytes());
        r.extend(70_000u64.to_le_bytes());
        r.extend(5_000_000_000u64.to_le_bytes());
        r.extend(6_000_000_000u64.to_le_bytes());
        assert_eq!(r.len(), ZIP64_EOCD_LEN);
        let z = parse_zip64_eocd(&r).unwrap();
        assert_eq!(
            (z.entries_total, z.cd_size, z.cd_offset),
            (70_000, 5_000_000_000, 6_000_000_000)
        );
        assert!(matches!(parse_zip64_eocd(&r[..40]), Err(Error::Corrupt(_))));
        assert!(matches!(
            parse_zip64_eocd(&[0u8; 56]),
            Err(Error::Corrupt(_))
        ));
    }
}
