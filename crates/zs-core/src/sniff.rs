//! Container identification from magic bytes. Never trusts URLs or `Content-Type`.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Container {
    Zip,
    SevenZ,
    Rar4,
    Rar5,
    Gzip,
    Zstd,
    Xz,
    Bzip2,
    Tar,
    Raw,
}

/// Identifies the container from the first bytes of an object (1 KiB is enough, because
/// the tar `ustar` marker sits at offset 257). Short or unknown input gives `Raw`.
pub fn sniff(head: &[u8]) -> Container {
    // RAR5 must be checked before RAR4: they share a 6-byte prefix.
    if head.starts_with(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00]) {
        Container::Rar5
    } else if head.starts_with(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00]) {
        Container::Rar4
    } else if head.starts_with(&[0x50, 0x4B, 0x03, 0x04])
        || head.starts_with(&[0x50, 0x4B, 0x05, 0x06])
    {
        Container::Zip
    } else if head.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        Container::SevenZ
    } else if head.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]) {
        Container::Xz
    } else if head.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        Container::Zstd
    } else if head.starts_with(&[0x1F, 0x8B]) {
        Container::Gzip
    } else if head.starts_with(b"BZh") {
        Container::Bzip2
    } else if head.get(257..262) == Some(b"ustar".as_slice()) {
        Container::Tar
    } else {
        Container::Raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_signatures() {
        assert_eq!(sniff(&[0x50, 0x4B, 0x03, 0x04, 0, 0]), Container::Zip);
        assert_eq!(sniff(&[0x50, 0x4B, 0x05, 0x06]), Container::Zip); // empty archive
    }

    #[test]
    fn sevenz_signature() {
        assert_eq!(
            sniff(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0, 4]),
            Container::SevenZ
        );
    }

    #[test]
    fn rar4_and_rar5_are_distinct() {
        assert_eq!(
            sniff(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00, 0xCF]),
            Container::Rar4
        );
        assert_eq!(
            sniff(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00]),
            Container::Rar5
        );
    }

    #[test]
    fn compression_signatures() {
        assert_eq!(sniff(&[0x1F, 0x8B, 8, 0]), Container::Gzip);
        assert_eq!(sniff(&[0x28, 0xB5, 0x2F, 0xFD, 0]), Container::Zstd);
        assert_eq!(
            sniff(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00, 0]),
            Container::Xz
        );
        assert_eq!(sniff(b"BZh9\x31\x41"), Container::Bzip2);
    }

    #[test]
    fn tar_marker_at_offset_257() {
        let mut block = vec![0u8; 512];
        block[257..262].copy_from_slice(b"ustar");
        assert_eq!(sniff(&block), Container::Tar);
        // A buffer too short to reach offset 262 is Raw.
        assert_eq!(sniff(&block[..261]), Container::Raw);
    }

    #[test]
    fn short_and_empty_input_is_raw() {
        assert_eq!(sniff(&[]), Container::Raw);
        assert_eq!(sniff(&[0x50]), Container::Raw);
        assert_eq!(sniff(&[0x1F]), Container::Raw);
    }

    #[test]
    fn truncated_signatures_are_raw() {
        assert_eq!(sniff(&[0x50, 0x4B, 0x03]), Container::Raw);
        assert_eq!(sniff(&[0x52, 0x61, 0x72, 0x21, 0x1A, 0x07]), Container::Raw);
        assert_eq!(sniff(&[0x37, 0x7A, 0xBC, 0xAF, 0x27]), Container::Raw);
    }

    #[test]
    fn garbage_is_raw() {
        assert_eq!(sniff(b"PK garbage after magic"), Container::Raw);
        assert_eq!(sniff(b"hello world, plain text"), Container::Raw);
        assert_eq!(sniff(&[0xFF; 600]), Container::Raw);
    }
}
