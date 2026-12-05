//! A minimal RAR5 writer for tests: stored (uncompressed) entries only. Real RAR files need
//! the proprietary `rar` tool, so the compressed and solid fixtures are real files kept in
//! `tests/fixtures`; this exists to build archives of arbitrary size and with names the real
//! tool would refuse to write (`../x`).

const SIG5: &[u8] = b"Rar!\x1a\x07\x01\x00";

pub enum RarItem<'a> {
    File(&'a str, &'a [u8]),
    Dir(&'a str),
}

fn put_vint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// Header CRC32 covers the header size field and the header body.
/// `data` is the size of the data area; file blocks always carry the field (even when 0),
/// as the real tool writes them and libarchive insists.
fn block(kind: u64, data: Option<u64>, specific: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    put_vint(&mut body, kind);
    put_vint(&mut body, if data.is_some() { 2 } else { 0 });
    if let Some(d) = data {
        put_vint(&mut body, d);
    }
    body.extend_from_slice(specific);
    let mut sized = Vec::new();
    put_vint(&mut sized, body.len() as u64);
    sized.extend_from_slice(&body);
    let mut out = crc32fast::hash(&sized).to_le_bytes().to_vec();
    out.extend_from_slice(&sized);
    out
}

/// A RAR5 archive holding `items` stored, in order.
pub fn rar5_stored(items: &[RarItem<'_>]) -> Vec<u8> {
    let mut out = SIG5.to_vec();
    out.extend(block(1, None, &[0])); // main header, archive flags 0
    for item in items {
        let mut s = Vec::new();
        let (name, data, dir) = match item {
            RarItem::File(n, d) => (*n, *d, false),
            RarItem::Dir(n) => (*n, &[][..], true),
        };
        // File flags: 1 = directory, 4 = data CRC32 present (the real tool writes it, as 0,
        // for directories too). Unix attributes are a full st_mode.
        put_vint(&mut s, if dir { 5 } else { 4 });
        put_vint(&mut s, data.len() as u64);
        put_vint(&mut s, if dir { 0o040_755 } else { 0o100_644 });
        s.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        if dir {
            let n = s.len();
            s[n - 4..].fill(0);
        }
        put_vint(&mut s, 0); // compression info: stored
        put_vint(&mut s, 1); // host OS: Unix
        put_vint(&mut s, name.len() as u64);
        s.extend_from_slice(name.as_bytes());
        out.extend(block(2, Some(data.len() as u64), &s));
        out.extend_from_slice(data);
    }
    out.extend(block(5, None, &[0])); // end of archive
    out
}
