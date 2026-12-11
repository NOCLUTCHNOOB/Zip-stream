//! Central directory header parsing.

use crate::bytes::{slice, u16_le, u32_le, u64_le};
use crate::crypt::{AesStrength, Encryption};
use zs_core::{Config, Error, Result};

pub const CD_SIG: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];
const CD_FIXED: usize = 46;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub name: String,
    pub version_made_by: u16,
    pub flags: u16,
    pub method: u16,
    pub dos_time: u16,
    pub dos_date: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_offset: u64,
    pub external_attrs: u32,
    pub encryption: Encryption,
}

/// Whether the entry is encrypted, and how. For WinZip AES (method 99) the real compression
/// method is in the extra field and replaces `method`.
fn find_encryption(extra: &[u8], flags: u16, method: &mut u16) -> Result<Encryption> {
    let mut aes = None;
    let mut p = 0usize;
    while p + 4 <= extra.len() {
        let id = u16_le(extra, p)?;
        let size = u16_le(extra, p + 2)? as usize;
        let data = slice(extra, p + 4, size)?;
        if id == 0x9901 {
            if data.len() != 7 || &data[2..4] != b"AE" {
                return Err(Error::Corrupt("bad AES extra field".into()));
            }
            let version = u16_le(data, 0)?;
            let strength = match data[4] {
                1 => AesStrength::Aes128,
                2 => AesStrength::Aes192,
                3 => AesStrength::Aes256,
                s => return Err(Error::Unsupported(format!("AES strength {s}"))),
            };
            if !(1..=2).contains(&version) {
                return Err(Error::Unsupported(format!("AES format version {version}")));
            }
            aes = Some((strength, version == 2, u16_le(data, 5)?));
        }
        p += 4 + size;
    }
    if *method == 99 {
        let (strength, v2, real) =
            aes.ok_or_else(|| Error::Corrupt("method 99 (AES) without its extra field".into()))?;
        *method = real;
        return Ok(Encryption::Aes { strength, v2 });
    }
    Ok(if flags & 0x0001 != 0 {
        Encryption::ZipCrypto
    } else {
        Encryption::None
    })
}

/// Applies the Zip64 extra field (id 0x0001). It holds, in this order, only the values whose
/// 32-bit field was 0xFFFFFFFF: uncompressed size, compressed size, local offset.
fn apply_zip64(extra: &[u8], e: &mut RawEntry, need: [bool; 3]) -> Result<()> {
    if !need.iter().any(|n| *n) {
        return Ok(());
    }
    let mut p = 0usize;
    while p + 4 <= extra.len() {
        let id = u16_le(extra, p)?;
        let size = u16_le(extra, p + 2)? as usize;
        let data = slice(extra, p + 4, size)?;
        if id == 0x0001 {
            let mut q = 0usize;
            if need[0] {
                e.uncompressed_size = u64_le(data, q)?;
                q += 8;
            }
            if need[1] {
                e.compressed_size = u64_le(data, q)?;
                q += 8;
            }
            if need[2] {
                e.local_offset = u64_le(data, q)?;
            }
            return Ok(());
        }
        p += 4 + size;
    }
    Err(Error::Corrupt("missing zip64 extra field".into()))
}

/// Parses exactly `expected_entries` central directory headers from `buf`.
pub fn parse_central(buf: &[u8], expected_entries: u64, cfg: &Config) -> Result<Vec<RawEntry>> {
    if expected_entries > cfg.max_entries {
        return Err(Error::LimitExceeded(format!(
            "{expected_entries} entries exceeds the limit of {}",
            cfg.max_entries
        )));
    }
    // A lying count cannot make us allocate more than the buffer could possibly hold.
    if expected_entries.saturating_mul(CD_FIXED as u64) > buf.len() as u64 {
        return Err(Error::Corrupt(
            "central directory shorter than its entry count".into(),
        ));
    }
    let mut out = Vec::with_capacity(expected_entries.min(1_000_000) as usize);
    let mut pos = 0usize;
    for _ in 0..expected_entries {
        if slice(buf, pos, 4)? != CD_SIG {
            return Err(Error::Corrupt(
                "bad central directory header signature".into(),
            ));
        }
        let flags = u16_le(buf, pos + 8)?;
        if flags & 0x0040 != 0 {
            return Err(Error::Unsupported(
                "strong (certificate) encryption is not supported".into(),
            ));
        }
        let c32 = u32_le(buf, pos + 20)?;
        let u32_ = u32_le(buf, pos + 24)?;
        let off32 = u32_le(buf, pos + 42)?;
        let name_len = u16_le(buf, pos + 28)? as usize;
        let extra_len = u16_le(buf, pos + 30)? as usize;
        let comment_len = u16_le(buf, pos + 32)? as usize;
        let name = String::from_utf8_lossy(slice(buf, pos + CD_FIXED, name_len)?).into_owned();
        let extra = slice(buf, pos + CD_FIXED + name_len, extra_len)?;
        slice(buf, pos + CD_FIXED + name_len + extra_len, comment_len)?;
        let mut e = RawEntry {
            name,
            version_made_by: u16_le(buf, pos + 4)?,
            flags,
            method: u16_le(buf, pos + 10)?,
            dos_time: u16_le(buf, pos + 12)?,
            dos_date: u16_le(buf, pos + 14)?,
            crc32: u32_le(buf, pos + 16)?,
            compressed_size: c32 as u64,
            uncompressed_size: u32_ as u64,
            local_offset: off32 as u64,
            external_attrs: u32_le(buf, pos + 38)?,
            encryption: Encryption::None,
        };
        e.encryption = find_encryption(extra, flags, &mut e.method)?;
        apply_zip64(
            extra,
            &mut e,
            [
                u32_ == 0xFFFF_FFFF,
                c32 == 0xFFFF_FFFF,
                off32 == 0xFFFF_FFFF,
            ],
        )?;
        out.push(e);
        pos += CD_FIXED + name_len + extra_len + comment_len;
    }
    if buf.get(pos..pos + 4) == Some(&CD_SIG[..]) {
        return Err(Error::Corrupt(
            "more central directory entries than declared".into(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[derive(Default)]
    pub(crate) struct Hdr<'a> {
        pub name: &'a str,
        pub flags: u16,
        pub method: u16,
        pub crc: u32,
        pub csize: u32,
        pub usize_: u32,
        pub offset: u32,
        pub extra: Vec<u8>,
        pub comment: &'a str,
        pub version_made: u16,
        pub ext_attrs: u32,
    }

    pub(crate) fn header(h: &Hdr) -> Vec<u8> {
        let mut v = CD_SIG.to_vec();
        v.extend(h.version_made.to_le_bytes());
        v.extend(20u16.to_le_bytes());
        v.extend(h.flags.to_le_bytes());
        v.extend(h.method.to_le_bytes());
        v.extend(0x1234u16.to_le_bytes()); // time
        v.extend(0x5678u16.to_le_bytes()); // date
        v.extend(h.crc.to_le_bytes());
        v.extend(h.csize.to_le_bytes());
        v.extend(h.usize_.to_le_bytes());
        v.extend((h.name.len() as u16).to_le_bytes());
        v.extend((h.extra.len() as u16).to_le_bytes());
        v.extend((h.comment.len() as u16).to_le_bytes());
        v.extend(0u16.to_le_bytes()); // disk start
        v.extend(0u16.to_le_bytes()); // internal attrs
        v.extend(h.ext_attrs.to_le_bytes());
        v.extend(h.offset.to_le_bytes());
        v.extend(h.name.as_bytes());
        v.extend(&h.extra);
        v.extend(h.comment.as_bytes());
        v
    }

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn parses_plain_entries() {
        let mut buf = header(&Hdr {
            name: "a.txt",
            method: 8,
            crc: 7,
            csize: 10,
            usize_: 20,
            offset: 0,
            ..Default::default()
        });
        buf.extend(header(&Hdr {
            name: "dir/",
            offset: 100,
            comment: "hi",
            ..Default::default()
        }));
        let v = parse_central(&buf, 2, &cfg()).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].name, "a.txt");
        assert_eq!(
            (
                v[0].method,
                v[0].crc32,
                v[0].compressed_size,
                v[0].uncompressed_size
            ),
            (8, 7, 10, 20)
        );
        assert_eq!((v[0].dos_time, v[0].dos_date), (0x1234, 0x5678));
        assert_eq!(v[1].name, "dir/");
        assert_eq!(v[1].local_offset, 100);
    }

    #[test]
    fn zip64_extra_supplies_all_three_values() {
        let mut extra = vec![0x01, 0x00, 24, 0];
        extra.extend(6_000_000_000u64.to_le_bytes()); // uncompressed
        extra.extend(5_000_000_000u64.to_le_bytes()); // compressed
        extra.extend(7_000_000_000u64.to_le_bytes()); // offset
        let buf = header(&Hdr {
            name: "big",
            csize: 0xFFFF_FFFF,
            usize_: 0xFFFF_FFFF,
            offset: 0xFFFF_FFFF,
            extra,
            ..Default::default()
        });
        let e = &parse_central(&buf, 1, &cfg()).unwrap()[0];
        assert_eq!(
            (e.uncompressed_size, e.compressed_size, e.local_offset),
            (6_000_000_000, 5_000_000_000, 7_000_000_000)
        );
    }

    #[test]
    fn zip64_extra_holds_only_the_marked_fields() {
        let mut extra = vec![0x01, 0x00, 8, 0];
        extra.extend(9_000_000_000u64.to_le_bytes());
        let buf = header(&Hdr {
            name: "x",
            csize: 5,
            usize_: 6,
            offset: 0xFFFF_FFFF,
            extra,
            ..Default::default()
        });
        let e = &parse_central(&buf, 1, &cfg()).unwrap()[0];
        assert_eq!(
            (e.uncompressed_size, e.compressed_size, e.local_offset),
            (6, 5, 9_000_000_000)
        );
    }

    #[test]
    fn zip64_extra_found_after_other_extra_fields() {
        let mut extra = vec![0x55, 0x54, 3, 0, 1, 2, 3]; // unrelated field first
        extra.extend([0x01, 0x00, 8, 0]);
        extra.extend(42u64.to_le_bytes());
        let buf = header(&Hdr {
            name: "x",
            usize_: 0xFFFF_FFFF,
            extra,
            ..Default::default()
        });
        assert_eq!(
            parse_central(&buf, 1, &cfg()).unwrap()[0].uncompressed_size,
            42
        );
    }

    #[test]
    fn missing_or_short_zip64_extra_is_corrupt() {
        let buf = header(&Hdr {
            name: "x",
            usize_: 0xFFFF_FFFF,
            ..Default::default()
        });
        assert!(matches!(
            parse_central(&buf, 1, &cfg()),
            Err(Error::Corrupt(_))
        ));
        let buf = header(&Hdr {
            name: "x",
            usize_: 0xFFFF_FFFF,
            extra: vec![1, 0, 4, 0, 1, 2, 3, 4],
            ..Default::default()
        });
        assert!(matches!(
            parse_central(&buf, 1, &cfg()),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn a_protected_entry_is_read_as_such() {
        let buf = header(&Hdr {
            name: "x",
            flags: 1,
            method: 8,
            ..Default::default()
        });
        let e = &parse_central(&buf, 1, &cfg()).unwrap()[0];
        assert_eq!((e.encryption, e.method), (Encryption::ZipCrypto, 8));
    }

    #[test]
    fn strong_encryption_is_unsupported() {
        let buf = header(&Hdr {
            name: "x",
            flags: 1 | 0x40,
            ..Default::default()
        });
        assert!(matches!(
            parse_central(&buf, 1, &cfg()),
            Err(Error::Unsupported(_))
        ));
    }

    /// The WinZip AES extra field: version, "AE", strength, the real method.
    fn aes_extra(version: u16, strength: u8, method: u16) -> Vec<u8> {
        let mut v = 0x9901u16.to_le_bytes().to_vec();
        v.extend(7u16.to_le_bytes());
        v.extend(version.to_le_bytes());
        v.extend(b"AE");
        v.push(strength);
        v.extend(method.to_le_bytes());
        v
    }

    #[test]
    fn winzip_aes_gives_the_real_method_and_strength() {
        for (version, strength, want) in [
            (1, 1, AesStrength::Aes128),
            (2, 2, AesStrength::Aes192),
            (2, 3, AesStrength::Aes256),
        ] {
            let buf = header(&Hdr {
                name: "x",
                flags: 1,
                method: 99,
                extra: aes_extra(version, strength, 8),
                ..Default::default()
            });
            let e = &parse_central(&buf, 1, &cfg()).unwrap()[0];
            assert_eq!(e.method, 8);
            assert_eq!(
                e.encryption,
                Encryption::Aes {
                    strength: want,
                    v2: version == 2
                }
            );
        }
    }

    #[test]
    fn broken_aes_fields_are_refused() {
        let with = |extra: Vec<u8>| {
            header(&Hdr {
                name: "x",
                flags: 1,
                method: 99,
                extra,
                ..Default::default()
            })
        };
        // Method 99 without its field.
        assert!(matches!(
            parse_central(&with(Vec::new()), 1, &cfg()),
            Err(Error::Corrupt(_))
        ));
        // An unknown strength or format version.
        assert!(matches!(
            parse_central(&with(aes_extra(2, 9, 8)), 1, &cfg()),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            parse_central(&with(aes_extra(3, 3, 8)), 1, &cfg()),
            Err(Error::Unsupported(_))
        ));
        // A wrong vendor id.
        let mut bad = aes_extra(2, 3, 8);
        bad[6] = b'X';
        assert!(matches!(
            parse_central(&with(bad), 1, &cfg()),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn count_mismatches_are_corrupt() {
        let one = header(&Hdr {
            name: "x",
            ..Default::default()
        });
        assert!(matches!(
            parse_central(&one, 2, &cfg()),
            Err(Error::Corrupt(_))
        ));
        let mut two = one.clone();
        two.extend(&one);
        assert!(matches!(
            parse_central(&two, 1, &cfg()),
            Err(Error::Corrupt(_))
        ));
        assert!(parse_central(&[], 0, &cfg()).unwrap().is_empty());
    }

    #[test]
    fn bad_signature_and_truncation_are_corrupt() {
        let mut buf = header(&Hdr {
            name: "name",
            ..Default::default()
        });
        assert!(matches!(
            parse_central(&buf[..buf.len() - 2], 1, &cfg()),
            Err(Error::Corrupt(_))
        ));
        buf[0] = 0;
        assert!(matches!(
            parse_central(&buf, 1, &cfg()),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn huge_entry_count_is_rejected_before_allocating() {
        let c = Config {
            max_entries: 10,
            ..Config::default()
        };
        assert!(matches!(
            parse_central(&[], 11, &c),
            Err(Error::LimitExceeded(_))
        ));
        assert!(matches!(
            parse_central(&[0u8; 100], 5_000_000, &cfg()),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn non_utf8_names_are_decoded_lossily() {
        let mut buf = header(&Hdr {
            name: "abc",
            ..Default::default()
        });
        buf[CD_FIXED + 1] = 0xFF;
        let v = parse_central(&buf, 1, &cfg()).unwrap();
        assert!(v[0].name.starts_with('a') && v[0].name.contains('\u{FFFD}'));
    }
}
