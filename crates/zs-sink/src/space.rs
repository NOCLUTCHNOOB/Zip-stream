//! Free-space queries and pre-allocation.

use std::fs::File;
use std::path::Path;

use fs4::FileExt;
use zs_core::Result;

/// How a file was grown to its final size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prealloc {
    /// Blocks were really reserved (`fallocate` or the platform equivalent).
    Reserved,
    /// Only `set_len` worked: the file is sparse and a full disk shows up late.
    SparseFallback,
}

/// Bytes available to this user on the filesystem holding `path`.
pub fn available_space(path: &Path) -> Result<u64> {
    Ok(fs4::available_space(path)?)
}

/// Grows `file` to exactly `len` bytes, reserving blocks when the platform can.
pub fn preallocate(file: &File, len: u64) -> Result<Prealloc> {
    let kind = match file.allocate(len) {
        Ok(()) => Prealloc::Reserved,
        Err(_) => Prealloc::SparseFallback,
    };
    if file.metadata()?.len() != len {
        file.set_len(len)?;
    }
    Ok(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_space_is_nonzero() {
        let d = tempfile::tempdir().unwrap();
        assert!(available_space(d.path()).unwrap() > 0);
    }

    #[test]
    fn preallocate_yields_exact_length() {
        let d = tempfile::tempdir().unwrap();
        let f = File::create(d.path().join("f")).unwrap();
        preallocate(&f, 1_000_003).unwrap();
        assert_eq!(f.metadata().unwrap().len(), 1_000_003);
        preallocate(&f, 1_000_003).unwrap(); // idempotent
        assert_eq!(f.metadata().unwrap().len(), 1_000_003);
        let z = File::create(d.path().join("zero")).unwrap();
        preallocate(&z, 0).unwrap();
        assert_eq!(z.metadata().unwrap().len(), 0);
    }
}
