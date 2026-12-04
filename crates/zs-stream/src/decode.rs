//! Decoders and container detection inside a decoded stream.

use std::io::{self, Cursor, Read};

use zs_core::{Container, Error, Result};

pub type Reader = Box<dyn Read + Send>;

/// Wraps `r` in the decoder for `container`. A tar needs none.
pub fn make_decoder(container: Container, r: Reader) -> Result<Reader> {
    match container {
        // MultiGzDecoder, not GzDecoder: the latter stops after the first member.
        Container::Gzip => Ok(Box::new(flate2::read::MultiGzDecoder::new(r))),
        Container::Zstd => Ok(Box::new(
            zstd::stream::read::Decoder::new(r)
                .map_err(|e| Error::Corrupt(format!("zstd: {e}")))?,
        )),
        Container::Xz => Ok(Box::new(liblzma::read::XzDecoder::new_multi_decoder(r))),
        Container::Tar => Ok(r),
        other => Err(Error::Unsupported(format!("{other:?} in stream mode"))),
    }
}

/// What a decoded stream holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inner {
    Tar,
    /// Anything else: one compressed file.
    Single,
}

/// Reads up to 512 bytes to look for the tar `ustar` marker at offset 257, then hands the
/// stream back with those bytes put in front again. Old V7 tars (no marker) count as single
/// files.
pub fn detect_inner(mut r: Reader) -> io::Result<(Inner, Reader)> {
    let mut head = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    while head.len() < 512 {
        let n = r.read(&mut chunk[..512 - head.len()])?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    let kind = if head.get(257..262) == Some(b"ustar".as_slice()) {
        Inner::Tar
    } else {
        Inner::Single
    };
    Ok((kind, Box::new(Cursor::new(head).chain(r))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zs_testkit::fixtures::{compressible, gzip, tar, zstd_bytes, TarItem};

    fn boxed(v: Vec<u8>) -> Reader {
        Box::new(Cursor::new(v))
    }

    fn read_all(mut r: Reader) -> Vec<u8> {
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        v
    }

    #[test]
    fn gzip_decodes_every_member() {
        let mut two = gzip(b"hello ");
        two.extend(gzip(b"world"));
        let r = make_decoder(Container::Gzip, boxed(two)).unwrap();
        assert_eq!(read_all(r), b"hello world");
    }

    #[test]
    fn zstd_decodes_concatenated_frames() {
        let mut two = zstd_bytes(b"abc");
        two.extend(zstd_bytes(b"def"));
        let r = make_decoder(Container::Zstd, boxed(two)).unwrap();
        assert_eq!(read_all(r), b"abcdef");
    }

    #[test]
    fn xz_round_trips_and_concatenated_streams_join() {
        use zs_testkit::fixtures::xz;
        let mut two = xz(b"hello ");
        two.extend(xz(b"world"));
        let r = make_decoder(Container::Xz, boxed(two)).unwrap();
        assert_eq!(read_all(r), b"hello world");
    }

    #[test]
    fn a_corrupted_xz_block_is_corrupt() {
        use zs_testkit::fixtures::xz;
        let mut x = xz(&compressible(3, 200_000));
        let mid = x.len() / 2;
        x[mid] ^= 0xFF;
        let mut r = make_decoder(Container::Xz, boxed(x)).unwrap();
        let e = zs_zip::decode::io_to_error(r.read_to_end(&mut Vec::new()).unwrap_err());
        assert!(matches!(e, Error::Corrupt(_)), "{e:?}");
    }

    #[test]
    fn tar_passes_through_and_others_are_unsupported() {
        let r = make_decoder(Container::Tar, boxed(vec![1, 2, 3])).unwrap();
        assert_eq!(read_all(r), [1, 2, 3]);
        assert!(matches!(
            make_decoder(Container::Bzip2, boxed(vec![])),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn corrupt_streams_map_to_corrupt() {
        let mut g = gzip(&compressible(1, 10_000));
        let mid = g.len() / 2;
        g[mid] ^= 0xFF;
        let mut r = make_decoder(Container::Gzip, boxed(g)).unwrap();
        let e = zs_zip::decode::io_to_error(r.read_to_end(&mut Vec::new()).unwrap_err());
        assert!(matches!(e, Error::Corrupt(_)), "{e:?}");
    }

    #[test]
    fn detects_tar_and_single_and_loses_no_bytes() {
        let t = tar(&[TarItem::File("a", vec![1; 700])]);
        let (k, r) = detect_inner(boxed(t.clone())).unwrap();
        assert_eq!(k, Inner::Tar);
        assert_eq!(read_all(r), t);
        let text = compressible(1, 5000);
        let (k, r) = detect_inner(boxed(text.clone())).unwrap();
        assert_eq!(k, Inner::Single);
        assert_eq!(read_all(r), text);
        let (k, r) = detect_inner(boxed(b"tiny".to_vec())).unwrap();
        assert_eq!(k, Inner::Single);
        assert_eq!(read_all(r), b"tiny");
        let (k, r) = detect_inner(boxed(vec![])).unwrap();
        assert_eq!(k, Inner::Single);
        assert!(read_all(r).is_empty());
    }
}
