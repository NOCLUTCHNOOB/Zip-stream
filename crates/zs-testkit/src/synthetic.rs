//! Large synthetic archives for performance tests. Stored entries only, so the byte
//! layout is predictable and building them is cheap.

use std::io::{Cursor, Write};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::fixtures::pseudo_random;

/// Name of the i-th entry made by `many_small`: spread over 100 directories.
pub fn small_name(i: usize) -> String {
    format!("d{:02}/f{i}.bin", i % 100)
}

/// Content of the i-th entry made by `many_small`.
pub fn small_data(i: usize, size: usize) -> Vec<u8> {
    pseudo_random(i as u64 + 1, size)
}

fn stored() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
}

/// `n` stored files of `size` bytes each.
pub fn many_small(n: usize, size: usize) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::with_capacity(n * (size + 80))));
    for i in 0..n {
        zip.start_file(small_name(i), stored())
            .expect("synthetic: start_file");
        zip.write_all(&small_data(i, size))
            .expect("synthetic: write_all");
    }
    zip.finish().expect("synthetic: finish").into_inner()
}

/// One stored file named `big.bin` holding `pseudo_random(7, size)`.
pub fn one_large(size: usize) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::with_capacity(size + 1024)));
    zip.start_file("big.bin", stored().large_file(size >= u32::MAX as usize))
        .expect("synthetic: start_file");
    zip.write_all(&pseudo_random(7, size))
        .expect("synthetic: write_all");
    zip.finish().expect("synthetic: finish").into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_small_has_every_entry() {
        let z = many_small(150, 100);
        let mut a = zip::ZipArchive::new(Cursor::new(z)).unwrap();
        assert_eq!(a.len(), 150);
        let f = a.by_index(120).unwrap();
        assert_eq!(f.name().unwrap(), small_name(120));
        assert_eq!(f.size(), 100);
    }

    #[test]
    fn one_large_is_one_entry() {
        let mut a = zip::ZipArchive::new(Cursor::new(one_large(5000))).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a.by_index(0).unwrap().size(), 5000);
    }
}
