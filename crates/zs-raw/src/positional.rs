//! Positional writes: write at an absolute offset without moving a shared cursor.

use std::fs::File;
use std::io;

/// Writes all of `buf` at `offset`. Safe to call from several threads on disjoint ranges.
#[cfg(unix)]
pub fn write_all_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
pub fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Reads exactly `buf.len()` bytes at `offset`.
#[cfg(unix)]
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let rest = buf;
        buf = &mut rest[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn two_threads_write_disjoint_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let f = Arc::new(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(dir.path().join("f"))
                .unwrap(),
        );
        f.set_len(2000).unwrap();
        let (a, b) = (f.clone(), f.clone());
        let t1 = std::thread::spawn(move || write_all_at(&a, &[1u8; 1000], 0).unwrap());
        let t2 = std::thread::spawn(move || write_all_at(&b, &[2u8; 1000], 1000).unwrap());
        t1.join().unwrap();
        t2.join().unwrap();
        let data = std::fs::read(dir.path().join("f")).unwrap();
        assert!(data[..1000].iter().all(|&x| x == 1));
        assert!(data[1000..].iter().all(|&x| x == 2));
        let mut buf = [0u8; 4];
        read_exact_at(&f, &mut buf, 998).unwrap();
        assert_eq!(buf, [1, 1, 2, 2]);
    }
}
