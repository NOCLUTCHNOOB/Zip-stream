//! `<out>.zsj`: marks a pre-allocated file as unfinished and records which blocks landed.
//!
//! Layout (little endian): `ZSJ1`, version u32, total_len u64, block_size u64, etag, last-modified
//! (each: flag u8, then length u32 + bytes when the flag is 1), bitmap length u32 + bytes,
//! CRC32 of everything before it.

use std::path::Path;

use zs_core::{Error, Result};

use crate::bitmap::BlockBitmap;

const MAGIC: &[u8; 4] = b"ZSJ1";
const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sidecar {
    pub total_len: u64,
    pub block_size: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub bitmap: BlockBitmap,
}

fn put_opt(out: &mut Vec<u8>, v: &Option<String>) {
    match v {
        None => out.push(0),
        Some(s) => {
            out.push(1);
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
    }
}

struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn opt(&mut self) -> Option<Option<String>> {
        match self.take(1)?[0] {
            0 => Some(None),
            1 => {
                let n = self.u32()? as usize;
                let b = self.take(n)?;
                Some(Some(String::from_utf8(b.to_vec()).ok()?))
            }
            _ => None,
        }
    }
}

impl Sidecar {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.total_len.to_le_bytes());
        out.extend_from_slice(&self.block_size.to_le_bytes());
        put_opt(&mut out, &self.etag);
        put_opt(&mut out, &self.last_modified);
        let bits = self.bitmap.serialize();
        out.extend_from_slice(&(bits.len() as u32).to_le_bytes());
        out.extend_from_slice(&bits);
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let bad = || Error::Corrupt("unreadable resume file (.zsj)".into());
        if data.len() < 8 {
            return Err(bad());
        }
        let (body, crc) = data.split_at(data.len() - 4);
        if crc32fast::hash(body).to_le_bytes() != crc {
            return Err(bad());
        }
        let mut c = Cur(body);
        if c.take(4).ok_or_else(bad)? != MAGIC || c.u32().ok_or_else(bad)? != VERSION {
            return Err(bad());
        }
        let total_len = c.u64().ok_or_else(bad)?;
        let block_size = c.u64().ok_or_else(bad)?;
        let etag = c.opt().ok_or_else(bad)?;
        let last_modified = c.opt().ok_or_else(bad)?;
        let n = c.u32().ok_or_else(bad)? as usize;
        let bits = c.take(n).ok_or_else(bad)?;
        if !c.0.is_empty() || block_size == 0 {
            return Err(bad());
        }
        let blocks = usize::try_from(total_len.div_ceil(block_size)).map_err(|_| bad())?;
        let bitmap = BlockBitmap::parse(blocks, bits).ok_or_else(bad)?;
        Ok(Self {
            total_len,
            block_size,
            etag,
            last_modified,
            bitmap,
        })
    }

    /// Writes `<path>.tmp` and renames it over `path`.
    pub fn save(&self, path: &Path) -> Result<()> {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = std::path::PathBuf::from(tmp);
        std::fs::write(&tmp, self.encode())?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        Self::decode(&std::fs::read(path)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Sidecar {
        let mut bitmap = BlockBitmap::new(13);
        bitmap.set(0);
        bitmap.set(12);
        Sidecar {
            total_len: 12 * 1024 + 5,
            block_size: 1024,
            etag: Some("\"abc\"".into()),
            last_modified: None,
            bitmap,
        }
    }

    #[test]
    fn round_trip_through_a_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.zsj");
        sample().save(&p).unwrap();
        assert_eq!(Sidecar::load(&p).unwrap(), sample());
        assert!(!d.path().join("x.zsj.tmp").exists());
    }

    #[test]
    fn torn_file_and_wrong_crc_and_magic_are_rejected() {
        let good = sample().encode();
        for cut in [0, 3, 10, good.len() - 1] {
            assert!(Sidecar::decode(&good[..cut]).is_err(), "cut {cut}");
        }
        let mut flipped = good.clone();
        flipped[20] ^= 1;
        assert!(matches!(Sidecar::decode(&flipped), Err(Error::Corrupt(_))));
        let mut magic = good.clone();
        magic[0] = b'X';
        let n = magic.len() - 4;
        let crc = crc32fast::hash(&magic[..n]).to_le_bytes();
        magic[n..].copy_from_slice(&crc);
        assert!(Sidecar::decode(&magic).is_err());
    }
}
