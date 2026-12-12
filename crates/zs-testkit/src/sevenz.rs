//! 7z fixtures built with sevenz-rust2's writer (no `7z` binary is needed).

use std::io::Cursor;

use sevenz_rust2::encoder_options::{AesEncoderOptions, EncoderOptions};
use sevenz_rust2::{
    ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, Password, SourceReader,
};

pub enum Item<'a> {
    File(&'a str, Vec<u8>),
    /// A file with no data (no stream in the archive).
    Empty(&'a str),
    Dir(&'a str),
    /// A unix symlink (mode bits in the attributes) whose stream holds the target.
    Symlink(&'a str, &'a str),
}

pub fn lzma2() -> Vec<EncoderConfiguration> {
    vec![EncoderConfiguration::new(EncoderMethod::LZMA2)]
}

/// No compression: the packed data is the files' bytes, one after the other.
pub fn copy() -> Vec<EncoderConfiguration> {
    method(EncoderMethod::COPY)
}

pub fn method(m: EncoderMethod) -> Vec<EncoderConfiguration> {
    vec![EncoderConfiguration::new(m)]
}

/// Builds an archive. `per_folder == 1` is non-solid (one folder per file); `0` puts every
/// file in a single solid folder; `n` groups `n` files per folder.
pub fn sevenz(
    items: &[Item<'_>],
    per_folder: usize,
    methods: Vec<EncoderConfiguration>,
) -> Vec<u8> {
    let mut w = ArchiveWriter::new(Cursor::new(Vec::new())).expect("7z writer");
    w.set_content_methods(methods);
    w.set_encrypt_header(false);
    write_items(&mut w, items, per_folder);
    w.finish().expect("finish 7z").into_inner()
}

fn write_items(w: &mut ArchiveWriter<Cursor<Vec<u8>>>, items: &[Item<'_>], per_folder: usize) {
    let mut group: Vec<(ArchiveEntry, Vec<u8>)> = Vec::new();
    let flush = |w: &mut ArchiveWriter<Cursor<Vec<u8>>>,
                 group: &mut Vec<(ArchiveEntry, Vec<u8>)>| {
        if group.is_empty() {
            return;
        }
        let taken = std::mem::take(group);
        if taken.len() == 1 {
            let (e, d) = taken.into_iter().next().expect("one entry");
            w.push_archive_entry(e, Some(Cursor::new(d))).expect("push");
        } else {
            let (entries, readers): (Vec<_>, Vec<_>) = taken
                .into_iter()
                .map(|(e, d)| (e, SourceReader::from(Cursor::new(d))))
                .unzip();
            w.push_archive_entries(entries, readers)
                .expect("push solid");
        }
    };
    for item in items {
        match item {
            Item::File(name, data) => {
                group.push((ArchiveEntry::new_file(name), data.clone()));
                if per_folder != 0 && group.len() == per_folder {
                    flush(w, &mut group);
                }
            }
            Item::Symlink(name, target) => {
                let mut e = ArchiveEntry::new_file(name);
                e.has_windows_attributes = true;
                e.windows_attributes = 0x8000 | (0o120777 << 16);
                group.push((e, target.as_bytes().to_vec()));
                if per_folder != 0 && group.len() == per_folder {
                    flush(w, &mut group);
                }
            }
            Item::Empty(name) => {
                flush(w, &mut group);
                w.push_archive_entry::<Cursor<Vec<u8>>>(ArchiveEntry::new_file(name), None)
                    .expect("empty");
            }
            Item::Dir(name) => {
                flush(w, &mut group);
                w.push_archive_entry::<Cursor<Vec<u8>>>(ArchiveEntry::new_directory(name), None)
                    .expect("dir");
            }
        }
    }
    flush(w, &mut group);
}

/// Content encrypted with AES-256 (header left readable unless `encrypt_header`).
pub fn sevenz_encrypted(items: &[Item<'_>], password: &str, encrypt_header: bool) -> Vec<u8> {
    sevenz_encrypted_with(items, password, encrypt_header, 0, EncoderMethod::LZMA2)
}

/// As `sevenz_encrypted`, with `per_folder` files per folder (see `sevenz`) and `inner` as the
/// compression under the encryption (`COPY` makes a wrong password produce garbage that only
/// the CRC catches).
pub fn sevenz_encrypted_with(
    items: &[Item<'_>],
    password: &str,
    encrypt_header: bool,
    per_folder: usize,
    inner: EncoderMethod,
) -> Vec<u8> {
    let mut w = ArchiveWriter::new(Cursor::new(Vec::new())).expect("7z writer");
    w.set_content_methods(vec![
        EncoderConfiguration::new(EncoderMethod::AES256_SHA256).with_options(EncoderOptions::Aes(
            AesEncoderOptions::new(Password::new(password)),
        )),
        EncoderConfiguration::new(inner),
    ]);
    w.set_encrypt_header(encrypt_header);
    write_items(&mut w, items, per_folder);
    w.finish().expect("finish 7z").into_inner()
}
