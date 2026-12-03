//! Local file header parsing from a forward-only stream.

use std::io::{self, Read};

use zs_core::{Error, Result};

use crate::bytes::u16_le;
use crate::decode::io_to_error;

pub const LOCAL_SIG: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];
const LOCAL_FIXED: usize = 30;

/// Reads and validates a local file header, consuming its name and extra field. The local
/// name must match the central directory's `expected_name` (compared after lossy UTF-8
/// decoding). Returns the number of bytes consumed. The local header's lengths may differ
/// from the central directory's, which is why the data start cannot be computed up front.
pub fn read_local_header<R: Read>(r: &mut R, expected_name: &[u8]) -> Result<u64> {
    let mut fixed = [0u8; LOCAL_FIXED];
    r.read_exact(&mut fixed).map_err(io_to_error)?;
    if fixed[..4] != LOCAL_SIG {
        return Err(Error::Corrupt("bad local header signature".into()));
    }
    let name_len = u16_le(&fixed, 26)? as usize;
    let extra_len = u16_le(&fixed, 28)? as u64;
    let mut name = vec![0u8; name_len];
    r.read_exact(&mut name).map_err(io_to_error)?;
    if String::from_utf8_lossy(&name).as_bytes() != expected_name {
        return Err(Error::Corrupt("local/central name mismatch".into()));
    }
    let skipped =
        io::copy(&mut r.by_ref().take(extra_len), &mut io::sink()).map_err(io_to_error)?;
    if skipped != extra_len {
        return Err(Error::Corrupt("truncated local header extra field".into()));
    }
    Ok(LOCAL_FIXED as u64 + name_len as u64 + extra_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn header(name: &str, extra: &[u8]) -> Vec<u8> {
        let mut v = LOCAL_SIG.to_vec();
        v.extend([20, 0, 0, 0, 8, 0, 0, 0, 0, 0]); // version, flags, method, time, date
        v.extend([0u8; 12]); // crc, sizes
        v.extend((name.len() as u16).to_le_bytes());
        v.extend((extra.len() as u16).to_le_bytes());
        v.extend(name.as_bytes());
        v.extend(extra);
        v
    }

    #[test]
    fn good_header_returns_consumed_and_leaves_data() {
        let mut data = header("a.txt", &[]);
        data.extend(b"PAYLOAD");
        let mut c = Cursor::new(data);
        assert_eq!(read_local_header(&mut c, b"a.txt").unwrap(), 35);
        let mut rest = String::new();
        c.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "PAYLOAD");
    }

    #[test]
    fn extra_field_longer_than_the_directorys_is_skipped() {
        let mut data = header("a.txt", &[7u8; 300]);
        data.extend(b"DATA");
        let mut c = Cursor::new(data);
        assert_eq!(read_local_header(&mut c, b"a.txt").unwrap(), 30 + 5 + 300);
        let mut rest = Vec::new();
        c.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"DATA");
    }

    #[test]
    fn bad_signature_short_read_and_name_mismatch() {
        let mut bad = header("a.txt", &[]);
        bad[0] = 0;
        assert!(matches!(
            read_local_header(&mut Cursor::new(bad), b"a.txt"),
            Err(Error::Corrupt(_))
        ));
        let short = header("a.txt", &[]);
        for cut in [0, 10, 29, 32] {
            let r = read_local_header(&mut Cursor::new(short[..cut].to_vec()), b"a.txt");
            assert!(matches!(r, Err(Error::Corrupt(_))), "cut {cut}: {r:?}");
        }
        let r = read_local_header(&mut Cursor::new(header("b.txt", &[])), b"a.txt");
        assert!(matches!(r, Err(Error::Corrupt(m)) if m.contains("mismatch")));
        let trunc_extra = header("a.txt", &[1u8; 50]);
        let r = read_local_header(&mut Cursor::new(trunc_extra[..60].to_vec()), b"a.txt");
        assert!(matches!(r, Err(Error::Corrupt(_))));
    }
}
