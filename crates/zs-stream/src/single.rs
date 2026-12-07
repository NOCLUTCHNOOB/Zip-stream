//! A compressed file that is not a tar: `data.csv.gz` becomes `data.csv`.

use std::io::Read;

use zs_core::{Container, ProgressEvent, ProgressSink, Result};
use zs_sink::{sanitize_entry_path, DestRoot, OpenMode};
use zs_zip::decode::io_to_error;

use crate::meter::Meter;

const CHUNK: usize = 64 * 1024;
const FALLBACK: &str = "output";

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Output name for a single compressed file: the URL's last path segment without its
/// `.gz`/`.zst`/`.zstd` suffix; `output` when nothing usable is left.
pub fn single_file_name(url: &reqwest::Url, container: Container) -> String {
    let seg = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .map(percent_decode)
        .unwrap_or_default();
    single_name(&seg, container)
}

/// The same rule for a file name that is not part of a URL. The suffix may be in any case.
pub fn single_name(file_name: &str, container: Container) -> String {
    let suffixes: &[&str] = match container {
        Container::Gzip => &[".gz"],
        Container::Zstd => &[".zst", ".zstd"],
        Container::Xz => &[".xz"],
        _ => &[],
    };
    let mut name = file_name;
    for s in suffixes {
        let cut = name.len().checked_sub(s.len());
        let tail = cut.and_then(|c| name.get(c..));
        if tail.is_some_and(|t| t.eq_ignore_ascii_case(s)) {
            name = &name[..name.len() - s.len()];
            break;
        }
    }
    if name.is_empty() || sanitize_entry_path(name).is_err() || name.contains('/') {
        FALLBACK.to_string()
    } else {
        name.to_string()
    }
}

/// Decodes `reader` into one new file named `name`. Returns the bytes written.
pub fn extract_single<R: Read>(
    mut reader: R,
    name: &str,
    root: &DestRoot,
    meter: &mut Meter,
    progress: &dyn ProgressSink,
    mode: OpenMode,
) -> Result<u64> {
    let rel = sanitize_entry_path(name)?;
    progress.on_event(ProgressEvent::EntryStarted {
        path: name.to_string(),
    });
    let mut writer = root.create_file(&rel, None, mode)?;
    let mut buf = vec![0u8; CHUNK];
    let mut written = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(io_to_error)?;
        if n == 0 {
            break;
        }
        meter.produced(n as u64, written + n as u64)?;
        writer.write_all(&buf[..n])?;
        written += n as u64;
    }
    let n = writer.finish(None, None, None)?;
    progress.on_event(ProgressEvent::EntryDone {
        path: name.to_string(),
        bytes: n,
    });
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(url: &str, c: Container) -> String {
        single_file_name(&reqwest::Url::parse(url).unwrap(), c)
    }

    #[test]
    fn names_come_from_the_last_segment() {
        assert_eq!(name("http://h/a/data.csv.gz", Container::Gzip), "data.csv");
        assert_eq!(
            name("http://h/a/data.csv.zst?x=1", Container::Zstd),
            "data.csv"
        );
        assert_eq!(
            name("http://h/my%20file.txt.gz", Container::Gzip),
            "my file.txt"
        );
        assert_eq!(name("http://h/plain", Container::Gzip), "plain");
        assert_eq!(name("http://h/.gz", Container::Gzip), "output");
        assert_eq!(name("http://h/", Container::Gzip), "output");
        assert_eq!(name("http://h/a/..%2Fx.gz", Container::Gzip), "output");
        assert_eq!(name("http://h/x.gz", Container::Zstd), "x.gz");
    }
}
