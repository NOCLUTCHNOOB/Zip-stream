//! URLs and names as front ends show them.

use std::path::PathBuf;

use reqwest::Url;
use zs_core::{Container, Error, Result};

/// Removes credentials, query strings and fragments from every URL inside `text`.
pub fn scrub(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("http") {
        let (head, tail) = rest.split_at(pos);
        out.push_str(head);
        if !(tail.starts_with("http://") || tail.starts_with("https://")) {
            out.push_str("http");
            rest = &tail[4..];
            continue;
        }
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | '>'))
            .unwrap_or(tail.len());
        let (url, after) = tail.split_at(end);
        let url = url.split(['?', '#']).next().unwrap_or(url);
        // Drop `user:pass@` from the authority.
        let scheme_end = url.find("://").map_or(0, |p| p + 3);
        let (scheme, auth_path) = url.split_at(scheme_end);
        let auth_len = auth_path.find('/').unwrap_or(auth_path.len());
        let (auth, path) = auth_path.split_at(auth_len);
        let auth = auth.rsplit('@').next().unwrap_or(auth);
        out.push_str(scheme);
        out.push_str(auth);
        out.push_str(path);
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Parses a link; only `http` and `https` are accepted.
pub fn parse_url(s: &str) -> Result<Url> {
    let u = Url::parse(s).map_err(|e| Error::Unsupported(format!("invalid URL: {e}")))?;
    match u.scheme() {
        "http" | "https" => Ok(u),
        other => Err(Error::Unsupported(format!(
            "unsupported URL scheme: {other}"
        ))),
    }
}

/// What a user typed or dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Link(Url),
    /// An existing file or folder on this computer.
    Path(PathBuf),
}

/// Anything with `://` is a link; everything else must be a path that exists.
pub fn parse_input(s: &str) -> Result<Input> {
    if s.contains("://") {
        return parse_url(s).map(Input::Link);
    }
    let path = PathBuf::from(s);
    // `metadata`, not `exists`, so that "permission denied" is not reported as "no such file".
    match std::fs::metadata(&path) {
        Ok(_) => Ok(Input::Path(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no such file: {s} (links must start with http:// or https://)"),
        ))),
        Err(e) => Err(e.into()),
    }
}

pub fn container_name(c: Container) -> &'static str {
    match c {
        Container::Zip => "zip",
        Container::SevenZ => "7z",
        Container::Rar4 => "rar4",
        Container::Rar5 => "rar5",
        Container::Gzip => "gzip",
        Container::Zstd => "zstd",
        Container::Xz => "xz",
        Container::Bzip2 => "bzip2",
        Container::Tar => "tar",
        Container::Raw => "unknown",
    }
}

/// Default output file name: the last non-empty path segment of the URL.
pub fn default_out_name(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut s| s.rfind(|p| !p.is_empty()))
        .filter(|n| *n != "." && *n != "..")
        .map_or_else(|| "download".to_string(), str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_strips_query_fragment_and_credentials() {
        assert_eq!(
            scrub("GET https://u:p@host.example/a/b.zip?token=SECRET&x=1#frag failed"),
            "GET https://host.example/a/b.zip failed"
        );
        assert_eq!(
            scrub("error sending request for url (http://h/x?sig=abc)"),
            "error sending request for url (http://h/x)"
        );
        assert_eq!(
            scrub("no urls, just http words"),
            "no urls, just http words"
        );
        assert_eq!(
            scrub("a http://h/p and https://h2/q?z=1 b"),
            "a http://h/p and https://h2/q b"
        );
    }

    #[test]
    fn default_output_name_comes_from_the_url() {
        let n = |s: &str| default_out_name(&Url::parse(s).unwrap());
        assert_eq!(n("http://h/a/b/file.iso?x=1"), "file.iso");
        assert_eq!(n("http://h/a/b/"), "b");
        assert_eq!(n("http://h/"), "download");
    }

    #[test]
    fn links_and_paths_are_told_apart() {
        assert!(matches!(parse_input("https://x/a.zip"), Ok(Input::Link(_))));
        assert!(parse_input("ftp://x/a.zip").is_err());
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().to_string_lossy().into_owned();
        assert_eq!(parse_input(&s).unwrap(), Input::Path(dir.path().into()));
        let e = parse_input("example.com/a.zip").unwrap_err().to_string();
        assert!(e.contains("no such file") && e.contains("https://"), "{e}");
    }

    #[test]
    fn urls_are_validated() {
        assert!(parse_url("https://x/y.zip").is_ok());
        assert!(parse_url("ftp://x/y.zip").is_err());
        assert!(parse_url("not a url").is_err());
    }
}
