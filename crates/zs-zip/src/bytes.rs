//! Bounds-checked little-endian readers. Every parser uses only these; they return
//! `Error::Corrupt` on overrun and never panic.

use zs_core::{Error, Result};

fn truncated(pos: usize, len: usize) -> Error {
    Error::Corrupt(format!("truncated data: need {len} bytes at offset {pos}"))
}

pub fn slice(buf: &[u8], pos: usize, len: usize) -> Result<&[u8]> {
    let end = pos.checked_add(len).ok_or_else(|| truncated(pos, len))?;
    buf.get(pos..end).ok_or_else(|| truncated(pos, len))
}

pub fn u16_le(buf: &[u8], pos: usize) -> Result<u16> {
    let s: [u8; 2] = slice(buf, pos, 2)?
        .try_into()
        .map_err(|_| truncated(pos, 2))?;
    Ok(u16::from_le_bytes(s))
}

pub fn u32_le(buf: &[u8], pos: usize) -> Result<u32> {
    let s: [u8; 4] = slice(buf, pos, 4)?
        .try_into()
        .map_err(|_| truncated(pos, 4))?;
    Ok(u32::from_le_bytes(s))
}

pub fn u64_le(buf: &[u8], pos: usize) -> Result<u64> {
    let s: [u8; 8] = slice(buf, pos, 8)?
        .try_into()
        .map_err(|_| truncated(pos, 8))?;
    Ok(u64::from_le_bytes(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values() {
        let b = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        assert_eq!(u16_le(&b, 0).unwrap(), 0x0201);
        assert_eq!(u32_le(&b, 1).unwrap(), 0x0504_0302);
        assert_eq!(u64_le(&b, 1).unwrap(), 0x0908_0706_0504_0302);
        assert_eq!(slice(&b, 2, 3).unwrap(), &[3, 4, 5]);
    }

    #[test]
    fn overrun_is_corrupt_not_panic() {
        let b = [0u8; 4];
        assert!(matches!(u16_le(&b, 3), Err(Error::Corrupt(_))));
        assert!(matches!(u32_le(&b, 1), Err(Error::Corrupt(_))));
        assert!(matches!(u64_le(&b, 0), Err(Error::Corrupt(_))));
        assert!(matches!(slice(&b, 5, 0), Err(Error::Corrupt(_))));
        assert!(matches!(slice(&b, usize::MAX, 2), Err(Error::Corrupt(_))));
        assert!(slice(&b, 4, 0).unwrap().is_empty());
    }
}
