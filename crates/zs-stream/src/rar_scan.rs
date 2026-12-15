//! A passive RAR5 header reader that sees the same bytes libarchive does.
//!
//! `compress-tools` hands out a `stat` per entry, which cannot tell a hard link (or a file
//! copy) from an empty file, and libarchive's RAR5 reader fails on encrypted entries with
//! messages that do not say "encrypted". This walks the block headers of the byte stream as
//! it flows by (data areas are only counted, never buffered) and records, per file header,
//! its name, its redirection type and whether it is encrypted.
//!
//! It also notes whether the end-of-archive block went by, which is what tells a complete
//! archive from one cut off between two entries (libarchive reports that as an empty tail).
//! RAR4 headers are walked too, for that and for the encryption flags.
//!
//! It never decides anything about the archive's contents; it only annotates. A stream whose
//! headers do not parse silently stops the scan (`lost`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const SIG5: &[u8] = b"Rar!\x1a\x07\x01\x00";
const SIG4: &[u8] = b"Rar!\x1a\x07\x00";
/// Headers larger than this are not walked (libarchive has its own limit).
const MAX_HEADER: u64 = 2 * 1024 * 1024;
/// Headers noted but not yet taken by the consumer; libarchive reads only a little ahead,
/// so this only bounds memory for a hostile stream.
const MAX_PENDING: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderInfo {
    pub name: String,
    /// RAR5 redirection type: 1 unix symlink, 2 windows symlink, 3 junction, 4 hard link,
    /// 5 file copy.
    pub redirect: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Shared {
    pub pending: VecDeque<HeaderInfo>,
    /// An encrypted file or encrypted headers were seen.
    pub encrypted: bool,
    /// A file that has data and is not encrypted was seen. (A directory or an empty file says
    /// nothing: a protected archive's folders and empty files carry no encryption record.)
    pub plain_data: bool,
    /// The end-of-archive block was seen.
    pub ended: bool,
    /// The scan could not follow the headers (it says nothing about completeness then).
    pub lost: bool,
}

pub type SharedScan = Arc<Mutex<Shared>>;

impl Shared {
    /// Takes the header belonging to the entry libarchive calls `name`: the first of the next
    /// few headers with that name, else (libarchive may rewrite names) simply the next one.
    pub fn take_for(&mut self, name: &str) -> Option<HeaderInfo> {
        let want = normalize(name);
        let hit = self
            .pending
            .iter()
            .take(8)
            .position(|h| normalize(&h.name) == want)
            .unwrap_or(0);
        self.pending.drain(..hit);
        self.pending.pop_front()
    }
}

/// What the first bytes of a file say about encryption: `Some(true)` when a file or the
/// headers are encrypted, `Some(false)` when a plain file with data (or the end) came first,
/// and `None` when `head` is not RAR or stops before it tells (folders and empty files do not
/// tell).
pub fn head_encrypted(head: &[u8]) -> Option<bool> {
    if !(head.starts_with(SIG5) || head.starts_with(SIG4)) {
        return None;
    }
    let shared: SharedScan = Arc::default();
    Scan::new(shared.clone()).feed(head);
    let g = shared.lock().ok()?;
    if g.encrypted {
        Some(true)
    } else if g.plain_data || g.ended {
        Some(false)
    } else {
        None
    }
}

enum Next {
    /// The size of the data area after the header (0 for none).
    Data(u64),
    End,
    Lost,
}

fn normalize(n: &str) -> String {
    n.replace('\\', "/").trim_end_matches('/').to_string()
}

enum State {
    Sig,
    Start,
    Body {
        total: usize,
    },
    /// Skipping a data area; `v4` says which header format follows it.
    Skip {
        left: u64,
        v4: bool,
    },
    /// RAR4 block: collecting the 7-byte prefix, then the rest of the header.
    Start4,
    Body4 {
        total: usize,
    },
    Done,
}

pub struct Scan {
    state: State,
    buf: Vec<u8>,
    shared: SharedScan,
}

fn vint(b: &[u8], at: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *b.get(*at)?;
        *at += 1;
        v |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

impl Scan {
    pub fn new(shared: SharedScan) -> Self {
        Self {
            state: State::Sig,
            buf: Vec::new(),
            shared,
        }
    }

    /// Feeds the next bytes of the stream, in order, exactly once each.
    pub fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            match self.state {
                State::Done => return,
                State::Skip { left, v4 } => {
                    let n = left.min(data.len() as u64);
                    data = &data[n as usize..];
                    self.state = if left > n {
                        State::Skip { left: left - n, v4 }
                    } else if v4 {
                        State::Start4
                    } else {
                        State::Start
                    };
                }
                State::Sig => {
                    // `Rar!\x1a\x07` then 0x00 (RAR4) or 0x01 0x00 (RAR5): decide after the
                    // 7th byte, never taking a byte that may belong to the first header.
                    let want = if self.buf.len() < 7 { 7 } else { SIG5.len() };
                    let take = (want - self.buf.len()).min(data.len());
                    self.buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if self.buf.len() == 7 {
                        if self.buf == SIG4 {
                            self.state = State::Start4;
                            self.buf.clear();
                        } else if !self.buf.starts_with(&SIG5[..7]) {
                            self.stop();
                        }
                    } else if self.buf.len() == SIG5.len() {
                        if self.buf == SIG5 {
                            self.state = State::Start;
                            self.buf.clear();
                        } else {
                            self.stop();
                        }
                    }
                }
                State::Start4 => {
                    let take = (7 - self.buf.len()).min(data.len());
                    self.buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if self.buf.len() == 7 {
                        let size = usize::from(u16::from_le_bytes([self.buf[5], self.buf[6]]));
                        if size < 7 {
                            self.stop();
                        } else if size == 7 {
                            // No more header bytes: handle the block now (nothing may follow).
                            let header = std::mem::take(&mut self.buf);
                            let next = self.parse4(&header);
                            self.advance(next, true);
                        } else {
                            self.state = State::Body4 { total: size };
                        }
                    }
                }
                State::Body4 { total } => {
                    let take = (total - self.buf.len()).min(data.len());
                    self.buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if self.buf.len() == total {
                        let header = std::mem::take(&mut self.buf);
                        let next = self.parse4(&header);
                        self.advance(next, true);
                    }
                }
                State::Start => {
                    // CRC32 (4 bytes) and the header size vint.
                    self.buf.push(data[0]);
                    data = &data[1..];
                    if self.buf.len() > 4 {
                        let mut at = 4;
                        match vint(&self.buf, &mut at) {
                            Some(size) if size > 0 && size <= MAX_HEADER => {
                                self.state = State::Body {
                                    total: at + size as usize,
                                };
                            }
                            Some(_) => self.stop(),
                            None if self.buf.len() >= 4 + 10 => self.stop(),
                            None => {}
                        }
                    }
                }
                State::Body { total } => {
                    let take = (total - self.buf.len()).min(data.len());
                    self.buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if self.buf.len() == total {
                        let header = std::mem::take(&mut self.buf);
                        let mut at = 4;
                        let _ = vint(&header, &mut at);
                        let next = self.parse(&header[at..]);
                        self.advance(next, false);
                    }
                }
            }
        }
    }

    /// The scan cannot follow the headers any more.
    fn stop(&mut self) {
        self.lock().lost = true;
        self.state = State::Done;
        self.buf.clear();
    }

    fn advance(&mut self, next: Next, v4: bool) {
        match next {
            Next::Data(0) => self.state = if v4 { State::Start4 } else { State::Start },
            Next::Data(left) => self.state = State::Skip { left, v4 },
            Next::End => {
                self.lock().ended = true;
                self.state = State::Done;
            }
            Next::Lost => self.stop(),
        }
    }

    /// One RAR4 block header (`h` includes the 7-byte prefix). Returns what follows it.
    fn parse4(&mut self, h: &[u8]) -> Next {
        let kind = h[2];
        let flags = u16::from_le_bytes([h[3], h[4]]);
        match kind {
            // Main header; 0x0080 = the headers after it are encrypted.
            0x73 if flags & 0x0080 != 0 => {
                self.lock().encrypted = true;
                return Next::Lost;
            }
            0x7b => return Next::End,
            // File header; 0x0004 = password.
            0x74 if flags & 0x0004 != 0 => self.lock().encrypted = true,
            _ => {}
        }
        if flags & 0x8000 == 0 {
            return Next::Data(0);
        }
        let Some(low) = h.get(7..11) else {
            return Next::Lost;
        };
        let mut add = u64::from(u32::from_le_bytes([low[0], low[1], low[2], low[3]]));
        if kind == 0x74 && flags & 0x0100 != 0 {
            let Some(high) = h.get(32..36) else {
                return Next::Lost;
            };
            add |= u64::from(u32::from_le_bytes([high[0], high[1], high[2], high[3]])) << 32;
        }
        Next::Data(add)
    }

    /// Parses one header body; returns the size of the data area that follows it.
    fn parse(&mut self, body: &[u8]) -> Next {
        self.parse_inner(body).unwrap_or(Next::Lost)
    }

    fn parse_inner(&mut self, body: &[u8]) -> Option<Next> {
        let mut at = 0;
        let kind = vint(body, &mut at)?;
        let flags = vint(body, &mut at)?;
        let extra = if flags & 1 != 0 {
            vint(body, &mut at)?
        } else {
            0
        };
        let data = if flags & 2 != 0 {
            vint(body, &mut at)?
        } else {
            0
        };
        match kind {
            // Archive encryption header: everything after it is encrypted.
            4 => {
                self.lock().encrypted = true;
                Some(Next::Lost)
            }
            // End of archive.
            5 => Some(Next::End),
            2 => {
                let info = file_header(body, at, extra)?;
                let mut shared = self.lock();
                if info.1 {
                    shared.encrypted = true;
                } else if !info.2 && data > 0 {
                    shared.plain_data = true;
                }
                if shared.pending.len() < MAX_PENDING {
                    shared.pending.push_back(info.0);
                }
                drop(shared);
                Some(Next::Data(data))
            }
            _ => Some(Next::Data(data)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `at` is the offset of the type-specific part. Returns (header, encrypted, is a directory).
fn file_header(body: &[u8], mut at: usize, extra: u64) -> Option<(HeaderInfo, bool, bool)> {
    let file_flags = vint(body, &mut at)?;
    let _unpacked = vint(body, &mut at)?;
    let _attrs = vint(body, &mut at)?;
    if file_flags & 2 != 0 {
        at = at.checked_add(4)?;
    }
    if file_flags & 4 != 0 {
        at = at.checked_add(4)?;
    }
    let _comp = vint(body, &mut at)?;
    let _os = vint(body, &mut at)?;
    let name_len = usize::try_from(vint(body, &mut at)?).ok()?;
    let name = body.get(at..at.checked_add(name_len)?)?;
    let name = String::from_utf8_lossy(name).into_owned();

    let mut redirect = None;
    let mut encrypted = false;
    let extra = usize::try_from(extra).ok()?;
    if extra > 0 {
        let mut p = body.len().checked_sub(extra)?;
        while p < body.len() {
            let size = usize::try_from(vint(body, &mut p)?).ok()?;
            let end = p.checked_add(size)?;
            let mut q = p;
            let kind = vint(body, &mut q)?;
            match kind {
                1 => encrypted = true,
                5 => redirect = vint(body, &mut q),
                _ => {}
            }
            p = end;
        }
    }
    Some((
        HeaderInfo { name, redirect },
        encrypted,
        file_flags & 1 != 0,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn block(kind: u64, flags: u64, extra: &[u8], data: u64, specific: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        put_vint(&mut body, kind);
        let mut fl = flags;
        if !extra.is_empty() {
            fl |= 1;
        }
        if data > 0 {
            fl |= 2;
        }
        put_vint(&mut body, fl);
        if !extra.is_empty() {
            put_vint(&mut body, extra.len() as u64);
        }
        if data > 0 {
            put_vint(&mut body, data);
        }
        body.extend_from_slice(specific);
        body.extend_from_slice(extra);
        let mut out = vec![0, 0, 0, 0];
        put_vint(&mut out, body.len() as u64);
        out.extend_from_slice(&body);
        out
    }

    fn file(name: &str, extra: &[u8], data: u64) -> Vec<u8> {
        let mut s = Vec::new();
        put_vint(&mut s, 0); // file flags
        put_vint(&mut s, data); // unpacked size
        put_vint(&mut s, 0o644); // attributes
        put_vint(&mut s, 0); // compression
        put_vint(&mut s, 1); // host os
        put_vint(&mut s, name.len() as u64);
        s.extend_from_slice(name.as_bytes());
        block(2, 0, extra, data, &s)
    }

    fn record(kind: u64, data: &[u8]) -> Vec<u8> {
        let mut inner = Vec::new();
        put_vint(&mut inner, kind);
        inner.extend_from_slice(data);
        let mut out = Vec::new();
        put_vint(&mut out, inner.len() as u64);
        out.extend_from_slice(&inner);
        out
    }

    fn scan(bytes: &[u8], step: usize) -> Shared {
        let shared: SharedScan = Arc::default();
        let mut s = Scan::new(shared.clone());
        for c in bytes.chunks(step) {
            s.feed(c);
        }
        let mut g = shared.lock().unwrap();
        Shared {
            pending: std::mem::take(&mut g.pending),
            encrypted: g.encrypted,
            plain_data: g.plain_data,
            ended: g.ended,
            lost: g.lost,
        }
    }

    /// A directory header (file flag 1), which a protected archive leaves unencrypted.
    fn folder(name: &str) -> Vec<u8> {
        let mut s = Vec::new();
        put_vint(&mut s, 1); // file flags: directory
        put_vint(&mut s, 0);
        put_vint(&mut s, 0o755);
        put_vint(&mut s, 0);
        put_vint(&mut s, 1);
        put_vint(&mut s, name.len() as u64);
        s.extend_from_slice(name.as_bytes());
        block(2, 0, &[], 0, &s)
    }

    fn start() -> Vec<u8> {
        let mut a = SIG5.to_vec();
        a.extend(block(1, 0, &[], 0, &[0]));
        a
    }

    #[test]
    fn folders_and_empty_files_do_not_decide_whether_the_archive_is_protected() {
        let enc = record(1, &[0]);
        // Folders first, then a protected file: protected.
        let mut a = start();
        a.extend(folder("d1"));
        a.extend(folder("d1/d2"));
        a.extend(file("d1/d2/secret.bin", &enc, 8));
        a.extend_from_slice(&[0; 8]);
        assert_eq!(head_encrypted(&a), Some(true));
        // Folders first, then a plain file: plain.
        let mut a = start();
        a.extend(folder("d1"));
        a.extend(file("d1/a.txt", &[], 5));
        a.extend_from_slice(b"hello");
        assert_eq!(head_encrypted(&a), Some(false));
        // Only folders and an empty file so far: not known yet.
        let mut a = start();
        a.extend(folder("d1"));
        a.extend(file("d1/empty", &[], 0));
        assert_eq!(head_encrypted(&a), None);
        // The end of the archive settles it.
        a.extend(block(5, 0, &[], 0, &[0]));
        assert_eq!(head_encrypted(&a), Some(false));
    }

    fn archive() -> Vec<u8> {
        let mut a = SIG5.to_vec();
        a.extend(block(1, 0, &[], 0, &[0])); // main header, archive flags 0
        a.extend(file("a.txt", &[], 5));
        a.extend_from_slice(b"hello"); // its data area
        let mut redir = Vec::new();
        put_vint(&mut redir, 4); // hard link
        put_vint(&mut redir, 0);
        put_vint(&mut redir, 5);
        redir.extend_from_slice(b"a.txt");
        a.extend(file("b.txt", &record(5, &redir), 0));
        a.extend(block(5, 0, &[], 0, &[0]));
        a
    }

    #[test]
    fn finds_names_and_redirections_whatever_the_chunking() {
        for step in [1, 3, 7, 4096] {
            let s = scan(&archive(), step);
            let v: Vec<_> = s.pending.iter().cloned().collect();
            assert_eq!(
                v,
                vec![
                    HeaderInfo {
                        name: "a.txt".into(),
                        redirect: None
                    },
                    HeaderInfo {
                        name: "b.txt".into(),
                        redirect: Some(4)
                    },
                ],
                "step {step}"
            );
            assert!(!s.encrypted);
        }
    }

    #[test]
    fn an_encryption_record_marks_the_archive() {
        let mut a = SIG5.to_vec();
        a.extend(block(1, 0, &[], 0, &[0]));
        a.extend(file("x", &record(1, &[0; 8]), 4));
        assert!(scan(&a, 5).encrypted);
    }

    #[test]
    fn an_archive_encryption_header_marks_the_archive() {
        let mut a = SIG5.to_vec();
        a.extend(block(4, 0, &[], 0, &[0; 4]));
        assert!(scan(&a, 64).encrypted);
    }

    #[test]
    fn garbage_and_other_formats_are_ignored() {
        assert!(scan(b"PK\x03\x04 not rar5 at all", 4).pending.is_empty());
        let mut a = SIG5.to_vec();
        a.extend_from_slice(&[0xff; 40]);
        let s = scan(&a, 3);
        assert!(s.pending.is_empty() && !s.encrypted);
    }

    #[test]
    fn the_end_block_tells_a_whole_archive_from_a_cut_one() {
        let a = archive();
        let whole = scan(&a, 9);
        assert!(whole.ended && !whole.lost);
        for cut in [10, 30, a.len() / 2, a.len() - 4] {
            let s = scan(&a[..cut], 9);
            assert!(!s.ended, "cut at {cut}");
        }
    }

    fn block4(kind: u8, flags: u16, add: Option<u32>, body: &[u8]) -> Vec<u8> {
        let flags = if add.is_some() { flags | 0x8000 } else { flags };
        let size = 7 + if add.is_some() { 4 } else { 0 } + body.len();
        let mut out = vec![0, 0, kind];
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&(size as u16).to_le_bytes());
        if let Some(a) = add {
            out.extend_from_slice(&a.to_le_bytes());
        }
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn rar4_blocks_are_walked_for_the_end_and_for_encryption() {
        let mut a = SIG4.to_vec();
        a.extend(block4(0x73, 0, None, &[0; 6]));
        a.extend(block4(0x74, 0, Some(5), &[0; 21]));
        a.extend_from_slice(b"hello");
        a.extend(block4(0x7b, 0, None, &[]));
        let s = scan(&a, 4);
        assert!(s.ended && !s.encrypted && !s.lost);
        assert!(!scan(&a[..a.len() - 3], 4).ended);

        let mut e = SIG4.to_vec();
        e.extend(block4(0x73, 0, None, &[0; 6]));
        e.extend(block4(0x74, 0x0004, Some(0), &[0; 21]));
        assert!(scan(&e, 8).encrypted);
        let mut h = SIG4.to_vec();
        h.extend(block4(0x73, 0x0080, None, &[0; 6]));
        let s = scan(&h, 8);
        assert!(s.encrypted && s.lost);
    }

    #[test]
    fn take_for_skips_unmatched_headers() {
        let mut s = scan(&archive(), 100);
        assert!(s.take_for("b.txt").is_some_and(|h| h.redirect == Some(4)));
        assert!(s.take_for("zzz").is_none());
        // A rewritten name still gets the next header.
        let mut s = scan(&archive(), 100);
        assert!(s.take_for("renamed").is_some_and(|h| h.name == "a.txt"));
    }
}
