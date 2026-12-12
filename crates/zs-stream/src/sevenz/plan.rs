//! Reads the 7z header and turns it into a validated extraction plan: one `FolderPlan` per
//! compressed folder, plus the entries that need no data. Nothing is downloaded beyond the
//! header, and every name and size is checked before the caller fetches anything else.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::SystemTime;

use sevenz_rust2::{Archive, EncoderMethod, Error as SzError, Password};
use tokio::runtime::Handle;
use zs_core::Password as UserPassword;
use zs_core::{ByteRange, Config, Error, RangeSource, Result};
use zs_sink::{sanitize_entry_path, RelPath, JOURNAL_DIR};
use zs_zip::decode::io_to_error;

use super::remote_seek::RemoteSeek;

pub const SIGNATURE: [u8; 6] = [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C];
pub const SIGNATURE_HEADER_SIZE: u64 = 32;
/// Largest dictionary / model any decoder may allocate for a folder (KiB).
pub const DECODER_MEMORY_KB: usize = 512 * 1024;
/// A random-access folder (several pack streams, e.g. BCJ2) is held in memory; this caps it.
pub const MAX_BUFFERED_FOLDER: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Symlink,
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    /// Position in the archive's file list: what the resume journal calls the entry.
    pub index: usize,
    pub name: String,
    pub rel: RelPath,
    pub size: u64,
    pub crc: Option<u32>,
    pub mtime: Option<SystemTime>,
    pub unix_mode: Option<u32>,
    pub kind: Kind,
}

#[derive(Clone, Debug)]
pub struct FolderPlan {
    /// Index of the folder (7z calls it a block) inside the archive.
    pub index: usize,
    /// Absolute byte range of the folder's packed streams.
    pub pack_range: ByteRange,
    /// Several pack streams (BCJ2): the decoder seeks between them, so the range is buffered.
    pub random_access: bool,
    pub unpack_size: u64,
    /// The folder's data is encrypted (and a password was given).
    pub encrypted: bool,
    /// Entries with data, in the order the decoder produces them.
    pub files: Vec<FileEntry>,
}

pub struct SevenPlan {
    pub archive: Arc<Archive>,
    pub folders: Vec<FolderPlan>,
    pub empty_files: Vec<FileEntry>,
    pub dirs: Vec<(RelPath, Option<u32>)>,
    pub skipped_symlinks: Vec<String>,
    pub total_unpack: u64,
    pub total_pack: u64,
    /// Range requests used to read the header.
    pub header_requests: u64,
}

fn map_error(e: SzError) -> Error {
    match e {
        SzError::PasswordRequired => Error::PasswordRequired,
        // Only the header can say this before any data is read: the password was wrong, or
        // there was none. `map_header_error` tells those apart.
        SzError::MaybeBadPassword(_) => Error::WrongPassword,
        SzError::BadSignature(_) => Error::Unsupported("not a 7z archive".into()),
        SzError::UnsupportedVersion { major, minor } => {
            Error::Unsupported(format!("7z format version {major}.{minor}"))
        }
        SzError::UnsupportedCompressionMethod(m) => {
            Error::Unsupported(format!("7z compression method {m}"))
        }
        SzError::Unsupported(m) | SzError::Other(m) if m.to_lowercase().contains("unsupported") => {
            Error::Unsupported(format!("7z: {m}"))
        }
        SzError::ExternalUnsupported => Error::Unsupported("7z external data".into()),
        SzError::MaxMemLimited { max_kb, actaul_kb } => Error::LimitExceeded(format!(
            "7z decoder needs {actaul_kb} KiB, over the {max_kb} KiB limit"
        )),
        SzError::EntryLimitExceeded { max, actual } => {
            Error::LimitExceeded(format!("7z lists {actual} entries, over the limit {max}"))
        }
        SzError::TotalSizeLimitExceeded { max, actual } => Error::LimitExceeded(format!(
            "7z unpacks to {actual} bytes, over the limit {max}"
        )),
        SzError::Io(io, _) | SzError::FileOpen(io, _) => io_to_error(io),
        SzError::ChecksumVerificationFailed | SzError::NextHeaderCrcMismatch => {
            Error::Corrupt("7z checksum mismatch".into())
        }
        other => Error::Corrupt(format!("7z: {other}")),
    }
}

/// Maps a decoding-time 7z error (folder data) to ours. In an encrypted folder a decoding
/// failure is almost always a wrong password (7-Zip says the same: "wrong password?"), since
/// AES gives garbage, not an error, when the key is wrong.
pub fn map_decode_error(e: SzError, encrypted: bool) -> Error {
    blame_password(map_error(e), encrypted)
}

/// In an encrypted folder, data that fails to decode or to match its CRC is read as a wrong
/// password.
pub fn blame_password(e: Error, encrypted: bool) -> Error {
    if encrypted && matches!(e, Error::Corrupt(_) | Error::CrcMismatch { .. }) {
        Error::WrongPassword
    } else {
        e
    }
}

pub fn is_aes(c: &sevenz_rust2::Coder) -> bool {
    c.encoder_method_id() == EncoderMethod::ID_AES256_SHA256
}

/// The 7z library's password for the user's.
pub fn sz_password(p: Option<&UserPassword>) -> Password {
    p.map_or_else(Password::empty, |p| Password::from(p.as_str()))
}

/// Blocking: parses the header through `RemoteSeek`. Call from `spawn_blocking`.
pub fn read_archive(
    src: Arc<dyn RangeSource>,
    handle: Handle,
    cfg: &Config,
    password: Option<&UserPassword>,
) -> Result<(Archive, u64)> {
    let total = src.identity().total_len;
    let mut rs = RemoteSeek::new(src, handle);
    let mut head = [0u8; SIGNATURE_HEADER_SIZE as usize];
    rs.read_exact(&mut head).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::Corrupt("file is shorter than a 7z signature header".into())
        } else {
            io_to_error(e)
        }
    })?;
    if head[..6] != SIGNATURE {
        return Err(Error::Unsupported("not a 7z archive".into()));
    }
    let word = |at: usize| {
        let mut b = [0u8; 8];
        b.copy_from_slice(&head[at..at + 8]);
        u64::from_le_bytes(b)
    };
    let (offset, size) = (word(12), word(20));
    let cap = cfg.max_entries.saturating_mul(512);
    if size > cap {
        return Err(Error::LimitExceeded(format!(
            "7z header is {size} bytes, over the limit {cap}"
        )));
    }
    match SIGNATURE_HEADER_SIZE
        .checked_add(offset)
        .and_then(|e| e.checked_add(size))
    {
        Some(end) if end <= total => {}
        _ => {
            return Err(Error::Corrupt(
                "7z header lies beyond the end of the file".into(),
            ))
        }
    }
    rs.seek(SeekFrom::Start(0)).map_err(io_to_error)?;
    let archive =
        Archive::read_with_memory_limit(&mut rs, &sz_password(password), DECODER_MEMORY_KB)
            .map_err(|e| match (map_error(e), password.is_some()) {
                // An encrypted header and a password that did not open it.
                (Error::WrongPassword | Error::PasswordRequired, true) => Error::WrongPassword,
                (Error::WrongPassword, false) => Error::PasswordRequired,
                (other, _) => other,
            })?;
    Ok((archive, rs.requests()))
}

/// 100 ns ticks since 1601-01-01 to `SystemTime`; `None` for dates before 1970 or absurd ones.
fn nt_to_system_time(ticks: u64) -> Option<SystemTime> {
    const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let since = ticks.checked_sub(UNIX_EPOCH_TICKS)?;
    SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::new(
        since / 10_000_000,
        (since % 10_000_000) as u32 * 100,
    ))
}

fn unix_mode(attrs: u32, has: bool) -> Option<u32> {
    // 7-Zip stores the unix mode in the high 16 bits when bit 15 is set.
    (has && attrs & 0x8000 != 0).then_some(attrs >> 16)
}

fn is_symlink(mode: Option<u32>) -> bool {
    mode.is_some_and(|m| m & 0o170000 == 0o120000)
}

/// CRC32 over every entry's name, size and checksum: changes whenever the archive's content
/// does, so a journal is never applied to a different archive.
pub fn plan_crc(archive: &Archive) -> u32 {
    let mut h = crc32fast::Hasher::new();
    for f in &archive.files {
        h.update(f.name.as_bytes());
        h.update(&[0, u8::from(f.is_directory)]);
        h.update(&f.size.to_le_bytes());
        h.update(&(if f.has_crc { f.crc as u32 } else { 0 }).to_le_bytes());
    }
    h.finalize()
}

pub fn build_plan(
    archive: Archive,
    total_len: u64,
    header_requests: u64,
    cfg: &Config,
    password: Option<&UserPassword>,
) -> Result<SevenPlan> {
    if archive.files.len() as u64 > cfg.max_entries {
        return Err(Error::LimitExceeded(format!(
            "7z lists {} entries, over the limit {}",
            archive.files.len(),
            cfg.max_entries
        )));
    }
    let tracker = zs_sink::LimitTracker::new(cfg);
    let first_pack = archive.stream_map.block_first_pack_stream_index();
    let offsets = archive.stream_map.pack_stream_offsets();
    let sizes = archive.pack_sizes();
    let mut folders: Vec<Option<FolderPlan>> = Vec::with_capacity(archive.blocks.len());
    let (mut total_unpack, mut total_pack) = (0u64, 0u64);

    for (b, block) in archive.blocks.iter().enumerate() {
        let encrypted = block.coders.iter().any(is_aes);
        if encrypted && password.is_none() {
            return Err(Error::PasswordRequired);
        }
        let first = *first_pack
            .get(b)
            .ok_or_else(|| Error::Corrupt("7z folder without pack streams".into()))?;
        let next = first_pack.get(b + 1).copied().unwrap_or(sizes.len());
        if next <= first || next > sizes.len() || next > offsets.len() {
            return Err(Error::Corrupt(
                "7z pack stream table is inconsistent".into(),
            ));
        }
        let start = SIGNATURE_HEADER_SIZE
            .checked_add(archive.pack_pos())
            .and_then(|v| v.checked_add(offsets[first]))
            .ok_or_else(|| Error::Corrupt("7z pack position overflows".into()))?;
        let end = SIGNATURE_HEADER_SIZE
            .checked_add(archive.pack_pos())
            .and_then(|v| v.checked_add(offsets[next - 1]))
            .and_then(|v| v.checked_add(sizes[next - 1]))
            .ok_or_else(|| Error::Corrupt("7z pack position overflows".into()))?;
        if end > total_len || start > end {
            return Err(Error::Corrupt(
                "7z pack streams lie beyond the end of the file".into(),
            ));
        }
        let random_access = next - first > 1;
        if random_access && end - start > MAX_BUFFERED_FOLDER {
            return Err(Error::Unsupported(format!(
                "7z folder with several pack streams larger than {} MiB",
                MAX_BUFFERED_FOLDER >> 20
            )));
        }
        let unpack = block.get_unpack_size();
        if unpack > 1024 * 1024 && unpack / (end - start).max(1) > cfg.max_ratio {
            return Err(Error::LimitExceeded(format!(
                "7z folder {b} expands {}x, over the ratio limit {}",
                unpack / (end - start).max(1),
                cfg.max_ratio
            )));
        }
        total_unpack = total_unpack.saturating_add(unpack);
        total_pack += end - start;
        folders.push(Some(FolderPlan {
            index: b,
            pack_range: ByteRange::new(start, end),
            random_access,
            unpack_size: unpack,
            encrypted,
            files: Vec::new(),
        }));
    }

    let mut empty_files = Vec::new();
    let mut dirs = Vec::new();
    let mut skipped = Vec::new();
    let mut seen = HashSet::new();
    for (i, f) in archive.files.iter().enumerate() {
        if f.is_anti_item {
            continue;
        }
        let rel = sanitize_entry_path(&f.name)?;
        if rel.components().first().map(String::as_str) == Some(JOURNAL_DIR) {
            return Err(Error::UnsafePath(format!(
                "{} collides with the resume journal directory",
                f.name
            )));
        }
        let mode = unix_mode(f.windows_attributes, f.has_windows_attributes);
        if f.is_directory {
            dirs.push((rel, mode.map(|m| m & 0o7777)));
            continue;
        }
        if !seen.insert(rel.to_unix_string().to_lowercase()) {
            return Err(Error::UnsafePath(format!(
                "case collision or duplicate entry: {}",
                rel.to_unix_string()
            )));
        }
        let entry = FileEntry {
            index: i,
            name: f.name.clone(),
            rel,
            size: f.size,
            crc: f.has_crc.then_some(f.crc as u32),
            mtime: f
                .has_last_modified_date
                .then(|| nt_to_system_time(u64::from(f.last_modified_date())))
                .flatten(),
            unix_mode: mode.map(|m| m & 0o7777).filter(|m| m & 0o400 != 0),
            kind: if is_symlink(mode) {
                Kind::Symlink
            } else {
                Kind::File
            },
        };
        if entry.kind == Kind::File {
            tracker.check_entry(entry.size, entry.size)?;
        }
        if entry.kind == Kind::Symlink {
            skipped.push(entry.name.clone());
        }
        if !f.has_stream {
            if entry.kind == Kind::File {
                empty_files.push(entry);
            }
            continue;
        }
        let b = archive
            .stream_map
            .file_block_index
            .get(i)
            .copied()
            .flatten()
            .ok_or_else(|| Error::Corrupt(format!("{}: entry has data but no folder", f.name)))?;
        if let Some(Some(folder)) = folders.get_mut(b) {
            folder.files.push(entry);
        }
    }
    let mut out = Vec::new();
    for folder in folders.into_iter().flatten() {
        let declared: u64 = folder.files.iter().map(|f| f.size).sum();
        if declared > folder.unpack_size {
            return Err(Error::Corrupt(format!(
                "7z folder {} holds files totalling {declared} bytes but unpacks to {}",
                folder.index, folder.unpack_size
            )));
        }
        if !folder.files.is_empty() {
            out.push(folder);
        }
    }
    Ok(SevenPlan {
        archive: Arc::new(archive),
        folders: out,
        empty_files,
        dirs,
        skipped_symlinks: skipped,
        total_unpack,
        total_pack,
        header_requests,
    })
}
