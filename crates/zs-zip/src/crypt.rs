//! Decryption of protected zip entries: the old "ZipCrypto" and WinZip AES (AE-1, AE-2).
//!
//! Everything here is synchronous and works on a `Read`, like the decoders it feeds. ZipCrypto
//! is weak and is supported only so old archives can be opened; AES is checked with the
//! entry's authentication code once the data has been read.

use std::io::{self, Read};

use aes::{Aes128, Aes192, Aes256};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ctr::Ctr128LE;
use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use sha1::Sha1;
use zs_core::{ByteRange, Error, Password, RangeSource, Result};

use crate::plan::{EntryKind, ZipPlan};

/// Bytes of the ZipCrypto header in front of the data.
pub const ZIPCRYPTO_HEADER: u64 = 12;
/// Bytes of the authentication code that ends an AES entry.
pub const AES_TAG: u64 = 10;
/// PBKDF2 rounds fixed by the WinZip AES format.
const AES_ROUNDS: u32 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AesStrength {
    Aes128,
    Aes192,
    Aes256,
}

impl AesStrength {
    pub fn key_len(self) -> usize {
        match self {
            Self::Aes128 => 16,
            Self::Aes192 => 24,
            Self::Aes256 => 32,
        }
    }

    pub fn salt_len(self) -> usize {
        self.key_len() / 2
    }
}

/// How an entry is protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encryption {
    None,
    ZipCrypto,
    /// `v2` is AE-2, which stores a zero CRC (the authentication code is the only check).
    Aes {
        strength: AesStrength,
        v2: bool,
    },
}

impl Encryption {
    pub fn is_encrypted(self) -> bool {
        self != Self::None
    }

    /// Bytes added to the compressed data: the header or salt in front plus any trailing code.
    pub fn overhead(self) -> u64 {
        match self {
            Self::None => 0,
            Self::ZipCrypto => ZIPCRYPTO_HEADER,
            Self::Aes { strength, .. } => strength.salt_len() as u64 + 2 + AES_TAG,
        }
    }

    /// Whether the entry's CRC field means anything (AE-2 stores zero).
    pub fn has_crc(self) -> bool {
        !matches!(self, Self::Aes { v2: true, .. })
    }
}

// ---- ZipCrypto -------------------------------------------------------------------------

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

fn crc_step(crc: u32, byte: u8) -> u32 {
    CRC_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8)
}

struct ZipCryptoKeys([u32; 3]);

impl ZipCryptoKeys {
    fn new(password: &[u8]) -> Self {
        let mut keys = Self([0x1234_5678, 0x2345_6789, 0x3456_7890]);
        for &b in password {
            keys.update(b);
        }
        keys
    }

    fn update(&mut self, plain: u8) {
        let k = &mut self.0;
        k[0] = crc_step(k[0], plain);
        k[1] = k[1]
            .wrapping_add(k[0] & 0xFF)
            .wrapping_mul(134_775_813)
            .wrapping_add(1);
        k[2] = crc_step(k[2], (k[1] >> 24) as u8);
    }

    fn decrypt(&mut self, cipher: u8) -> u8 {
        let temp = (self.0[2] | 2) as u16;
        let plain = cipher ^ ((temp.wrapping_mul(temp ^ 1)) >> 8) as u8;
        self.update(plain);
        plain
    }
}

// ---- WinZip AES ------------------------------------------------------------------------

enum Ctr {
    A128(Ctr128LE<Aes128>),
    A192(Ctr128LE<Aes192>),
    A256(Ctr128LE<Aes256>),
}

impl Ctr {
    fn new(strength: AesStrength, key: &[u8]) -> Result<Self> {
        // WinZip's counter is a 128-bit little-endian block count starting at 1.
        let mut iv = [0u8; 16];
        iv[0] = 1;
        let bad = |_| Error::Corrupt("bad AES key length".into());
        Ok(match strength {
            AesStrength::Aes128 => Self::A128(Ctr128LE::new_from_slices(key, &iv).map_err(bad)?),
            AesStrength::Aes192 => Self::A192(Ctr128LE::new_from_slices(key, &iv).map_err(bad)?),
            AesStrength::Aes256 => Self::A256(Ctr128LE::new_from_slices(key, &iv).map_err(bad)?),
        })
    }

    fn apply(&mut self, buf: &mut [u8]) {
        match self {
            Self::A128(c) => c.apply_keystream(buf),
            Self::A192(c) => c.apply_keystream(buf),
            Self::A256(c) => c.apply_keystream(buf),
        }
    }
}

struct AesState {
    ctr: Ctr,
    mac: Hmac<Sha1>,
    /// Ciphertext bytes still to come before the authentication code.
    left: u64,
}

enum Mode {
    Plain,
    ZipCrypto(ZipCryptoKeys),
    Aes(Box<AesState>),
}

/// Reads the plain (still compressed) data of one entry out of its encrypted bytes.
pub struct Decrypted<R: Read> {
    inner: R,
    mode: Mode,
    crc_ok: bool,
    aes: bool,
}

fn read_exact_or_corrupt<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<()> {
    r.read_exact(buf).map_err(crate::decode::io_to_error)
}

impl<R: Read> Decrypted<R> {
    /// Starts reading an entry whose bytes (`compressed_size` of them, header included) come
    /// from `inner`. For an unprotected entry this is a plain pass-through.
    ///
    /// `check_byte_crc`/`check_byte_time` are the bytes a ZipCrypto header must end with: the
    /// top byte of the CRC, or of the DOS time when the entry has a data descriptor.
    pub fn open(
        mut inner: R,
        enc: Encryption,
        compressed_size: u64,
        check: ZipCryptoCheck,
        password: Option<&Password>,
    ) -> Result<Self> {
        let mode = match enc {
            Encryption::None => Mode::Plain,
            Encryption::ZipCrypto => {
                let password = password.ok_or(Error::PasswordRequired)?;
                if compressed_size < ZIPCRYPTO_HEADER {
                    return Err(Error::Corrupt(
                        "protected entry shorter than its header".into(),
                    ));
                }
                let mut keys = ZipCryptoKeys::new(password.as_bytes());
                let mut header = [0u8; ZIPCRYPTO_HEADER as usize];
                read_exact_or_corrupt(&mut inner, &mut header)?;
                let mut last = 0;
                for b in header {
                    last = keys.decrypt(b);
                }
                if last != check.crc_byte && Some(last) != check.time_byte {
                    return Err(Error::WrongPassword);
                }
                Mode::ZipCrypto(keys)
            }
            Encryption::Aes { strength, .. } => {
                let password = password.ok_or(Error::PasswordRequired)?;
                let salt_len = strength.salt_len();
                if compressed_size < enc.overhead() {
                    return Err(Error::Corrupt(
                        "protected entry shorter than its header".into(),
                    ));
                }
                let mut salt = vec![0u8; salt_len];
                read_exact_or_corrupt(&mut inner, &mut salt)?;
                let mut verify = [0u8; 2];
                read_exact_or_corrupt(&mut inner, &mut verify)?;
                let key_len = strength.key_len();
                let mut derived = vec![0u8; key_len * 2 + 2];
                pbkdf2::pbkdf2_hmac::<Sha1>(password.as_bytes(), &salt, AES_ROUNDS, &mut derived);
                if derived[key_len * 2..] != verify {
                    return Err(Error::WrongPassword);
                }
                let ctr = Ctr::new(strength, &derived[..key_len])?;
                let mac = <Hmac<Sha1> as KeyInit>::new_from_slice(&derived[key_len..key_len * 2])
                    .map_err(|_| Error::Corrupt("bad AES key length".into()))?;
                Mode::Aes(Box::new(AesState {
                    ctr,
                    mac,
                    left: compressed_size - enc.overhead(),
                }))
            }
        };
        Ok(Self {
            inner,
            mode,
            crc_ok: enc.has_crc(),
            aes: matches!(enc, Encryption::Aes { .. }),
        })
    }

    /// Whether the entry's CRC can be checked (false for AE-2).
    pub fn crc_applies(&self) -> bool {
        self.crc_ok
    }

    /// Call once the decoder is done. For AES this reads whatever ciphertext the decoder left
    /// unread, then the authentication code, and checks it. A mismatch means the data was
    /// changed or damaged, or (very rarely) the password was wrong but passed the quick check.
    pub fn finish(mut self) -> Result<()> {
        let Mode::Aes(state) = &mut self.mode else {
            return Ok(());
        };
        let mut buf = [0u8; 8192];
        while state.left > 0 {
            let want = buf.len().min(state.left as usize);
            let n = self
                .inner
                .read(&mut buf[..want])
                .map_err(crate::decode::io_to_error)?;
            if n == 0 {
                return Err(Error::Corrupt("protected data cut short".into()));
            }
            state.mac.update(&buf[..n]);
            state.left -= n as u64;
        }
        let mut tag = [0u8; AES_TAG as usize];
        read_exact_or_corrupt(&mut self.inner, &mut tag)?;
        let Mode::Aes(state) = self.mode else {
            return Ok(());
        };
        state.mac.verify_truncated_left(&tag).map_err(|_| {
            Error::Corrupt(
                "protected data failed its check (damaged, or the password is wrong)".into(),
            )
        })
    }

    pub fn is_aes(&self) -> bool {
        self.aes
    }
}

impl<R: Read> Read for Decrypted<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        match &mut self.mode {
            Mode::Plain => self.inner.read(out),
            Mode::ZipCrypto(keys) => {
                let n = self.inner.read(out)?;
                for b in &mut out[..n] {
                    *b = keys.decrypt(*b);
                }
                Ok(n)
            }
            Mode::Aes(state) => {
                if state.left == 0 || out.is_empty() {
                    return Ok(0);
                }
                let want = out.len().min(state.left as usize);
                let n = self.inner.read(&mut out[..want])?;
                state.mac.update(&out[..n]);
                state.ctr.apply(&mut out[..n]);
                state.left -= n as u64;
                Ok(n)
            }
        }
    }
}

/// The bytes a ZipCrypto header may end with when the password is right.
#[derive(Debug, Clone, Copy)]
pub struct ZipCryptoCheck {
    pub crc_byte: u8,
    /// Set when the entry has a data descriptor, so writers could not know the CRC.
    pub time_byte: Option<u8>,
}

impl ZipCryptoCheck {
    pub fn new(crc: u32, dos_time: u16, flags: u16) -> Self {
        Self {
            crc_byte: (crc >> 24) as u8,
            time_byte: (flags & 0x0008 != 0).then_some((dos_time >> 8) as u8),
        }
    }

    pub fn none() -> Self {
        Self {
            crc_byte: 0,
            time_byte: None,
        }
    }
}

/// Checks a password against the first bytes of an entry's data without decoding anything.
/// `head` must hold at least `Encryption::overhead`'s leading part: the 12-byte header, or the
/// salt and 2 check bytes. Returns `WrongPassword` if the quick check fails.
pub fn check_password(
    enc: Encryption,
    head: &[u8],
    check: ZipCryptoCheck,
    password: &Password,
) -> Result<()> {
    let need = match enc {
        Encryption::None => return Ok(()),
        Encryption::ZipCrypto => ZIPCRYPTO_HEADER as usize,
        Encryption::Aes { strength, .. } => strength.salt_len() + 2,
    };
    if head.len() < need {
        return Err(Error::Corrupt(
            "protected entry shorter than its header".into(),
        ));
    }
    // Reuse the real opening code with the header as the whole input.
    let size = if matches!(enc, Encryption::ZipCrypto) {
        ZIPCRYPTO_HEADER
    } else {
        enc.overhead()
    };
    let mut padded = head[..need].to_vec();
    padded.resize(size as usize, 0);
    Decrypted::open(io::Cursor::new(padded), enc, size, check, Some(password)).map(|_| ())
}

/// Looks at the first protected file of the archive and checks the password against its first
/// few bytes, with two tiny ranged reads, so a wrong or missing password is reported before
/// anything is downloaded. Does nothing for an archive without protected files.
pub async fn check_early(
    src: &dyn RangeSource,
    plan: &ZipPlan,
    password: Option<&Password>,
) -> Result<()> {
    let Some(e) = plan
        .entries
        .iter()
        .find(|e| e.kind != EntryKind::Dir && e.encryption.is_encrypted())
    else {
        return Ok(());
    };
    let password = password.ok_or(Error::PasswordRequired)?;
    let fixed = src
        .read_range(ByteRange::new(e.local_offset, e.local_offset + 30))
        .await?;
    if fixed.len() < 30 || fixed[..4] != crate::local::LOCAL_SIG {
        return Err(Error::Corrupt("bad local header signature".into()));
    }
    let name_len = u64::from(u16::from_le_bytes([fixed[26], fixed[27]]));
    let extra_len = u64::from(u16::from_le_bytes([fixed[28], fixed[29]]));
    let start = e.local_offset + 30 + name_len + extra_len;
    let need = match e.encryption {
        Encryption::None => return Ok(()),
        Encryption::ZipCrypto => ZIPCRYPTO_HEADER,
        Encryption::Aes { strength, .. } => strength.salt_len() as u64 + 2,
    };
    if start + need > e.span.end {
        return Err(Error::Corrupt(
            "protected entry shorter than its header".into(),
        ));
    }
    let head = src.read_range(ByteRange::new(start, start + need)).await?;
    let check = ZipCryptoCheck::new(e.crc32, e.dos_time.1, e.flags);
    check_password(e.encryption, &head, check, password)
}

/// The part of an entry's data that is plain: its size minus header and code.
pub fn payload_len(compressed_size: u64, enc: Encryption) -> u64 {
    compressed_size.saturating_sub(enc.overhead())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_table_matches_the_standard() {
        // CRC-32 of "123456789" is 0xCBF43926 (init and final xor with all ones).
        let mut c = 0xFFFF_FFFFu32;
        for b in b"123456789" {
            c = crc_step(c, *b);
        }
        assert_eq!(c ^ 0xFFFF_FFFF, 0xCBF4_3926);
    }

    #[test]
    fn overhead_sizes() {
        assert_eq!(Encryption::ZipCrypto.overhead(), 12);
        let e = Encryption::Aes {
            strength: AesStrength::Aes256,
            v2: false,
        };
        assert_eq!(e.overhead(), 16 + 2 + 10);
        assert_eq!(
            Encryption::Aes {
                strength: AesStrength::Aes128,
                v2: true
            }
            .overhead(),
            8 + 2 + 10
        );
        assert!(!Encryption::Aes {
            strength: AesStrength::Aes128,
            v2: true
        }
        .has_crc());
    }
}
