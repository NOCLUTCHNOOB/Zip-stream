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

/// Refuses to start when `needed` bytes (plus a safety margin of max(2%, 64 MiB)) do not fit
/// on the filesystem that holds (or will hold) `dest`. `free_override` replaces the real free
/// space (tests). The error reads `need X, have Y`.
pub fn ensure_space(dest: &Path, needed: u64, free_override: Option<u64>) -> Result<()> {
    let have = match free_override {
        Some(v) => v,
        None => {
            // `dest` may not exist yet: ask the nearest existing ancestor.
            let mut probe = dest;
            while !probe.exists() {
                match probe.parent() {
                    Some(p) if !p.as_os_str().is_empty() => probe = p,
                    _ => {
                        probe = Path::new(".");
                        break;
                    }
                }
            }
            available_space(probe)?
        }
    };
    let margin = (needed / 50).max(64 * 1024 * 1024);
    if needed.saturating_add(margin) > have {
        return Err(zs_core::Error::LimitExceeded(format!(
            "need {needed} bytes (plus margin {margin}), have {have}"
        )));
    }
    Ok(())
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
    fn ensure_space_margin_and_override() {
        let d = tempfile::tempdir().unwrap();
        assert!(ensure_space(d.path(), 0, Some(64 * 1024 * 1024)).is_ok());
        assert!(ensure_space(d.path(), 0, Some(1000)).is_err());
        let gb = 1u64 << 30;
        assert!(ensure_space(d.path(), gb, Some(gb + gb / 50 + 64 * 1024 * 1024)).is_ok());
        let e = ensure_space(d.path(), gb, Some(gb)).unwrap_err();
        assert!(e.to_string().contains("need"), "{e}");
        // A destination that does not exist yet is judged by its nearest existing ancestor.
        assert!(ensure_space(&d.path().join("a/b/c"), 1, None).is_ok());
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
