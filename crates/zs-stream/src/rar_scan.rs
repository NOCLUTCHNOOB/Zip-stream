//! A passive RAR5 header reader that sees the same bytes libarchive does.
//!
//! `compress-tools` hands out a `stat` per entry, which cannot tell a hard link (or a file
//! copy) from an empty file, and libarchive's RAR5 reader fails on encrypted entries with
//! messages that do not say "encrypted". This walks the block headers of the byte stream as
//! it flows by (data areas are only counted, never buffered) and records, per file header,
//! its name, its redirection type and whether it is encrypted.
//!
//! It never decides anything about the archive's contents; it only annotates. A stream that
//! is not RAR5, or a header that does not parse, silently stops the scan.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const SIG5: &[u8] = b"Rar!\x1a\x07\x01\x00";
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

fn normalize(n: &str) -> String {
    n.replace('\\', "/").trim_end_matches('/').to_string()
}

enum State {
    Sig,
    Start,
    Body { total: usize },
    Skip(u64),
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
                State::Skip(left) => {
                    let n = left.min(data.len() as u64);
                    data = &data[n as usize..];
                    self.state = if left == n {
                        State::Start
                    } else {
                        State::Skip(left - n)
                    };
                }
                State::Sig => {
                    let take = (SIG5.len() - self.buf.len()).min(data.len());
                    self.buf.extend_from_slice(&data[..take]);
                    data = &data[take..];
                    if self.buf.len() == SIG5.len() {
                        self.state = if self.buf == SIG5 {
                            State::Start
                        } else {
                            State::Done
                        };
                        self.buf.clear();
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
                        match self.parse(&header[at..]) {
                            Some(0) => self.state = State::Start,
                            Some(n) => self.state = State::Skip(n),
                            None => self.stop(),
                        }
                    }
                }
            }
        }
    }

    fn stop(&mut self) {
        self.state = State::Done;
        self.buf.clear();
    }

    /// Parses one header body; returns the size of the data area that follows it.
    fn parse(&mut self, body: &[u8]) -> Option<u64> {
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
                None
            }
            // End of archive.
            5 => None,
            2 => {
                let info = file_header(body, at, extra)?;
                let mut shared = self.lock();
                if info.1 {
                    shared.encrypted = true;
                }
                if shared.pending.len() < MAX_PENDING {
                    shared.pending.push_back(info.0);
                }
                drop(shared);
                Some(data)
            }
            _ => Some(data),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `at` is the offset of the type-specific part. Returns (header, encrypted).
fn file_header(body: &[u8], mut at: usize, extra: u64) -> Option<(HeaderInfo, bool)> {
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
    Some((HeaderInfo { name, redirect }, encrypted))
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
        }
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
    fn take_for_skips_unmatched_headers() {
        let mut s = scan(&archive(), 100);
        assert!(s.take_for("b.txt").is_some_and(|h| h.redirect == Some(4)));
        assert!(s.take_for("zzz").is_none());
        // A rewritten name still gets the next header.
        let mut s = scan(&archive(), 100);
        assert!(s.take_for("renamed").is_some_and(|h| h.name == "a.txt"));
    }
}
