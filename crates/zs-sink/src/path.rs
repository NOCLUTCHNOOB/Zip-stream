//! Pure entry-path sanitising. No filesystem access.

use zs_core::{Error, Result};

const MAX_PATH_BYTES: usize = 4096;
const MAX_COMPONENT_BYTES: usize = 255;

/// A validated relative path: no empty, `.` or `..` components, no prefixes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelPath {
    components: Vec<String>,
}

impl RelPath {
    pub fn components(&self) -> &[String] {
        &self.components
    }

    /// `a/b/c` with forward slashes, for logs, case-folding keys and the journal.
    pub fn to_unix_string(&self) -> String {
        self.components.join("/")
    }

    pub fn to_path_buf(&self) -> std::path::PathBuf {
        self.components.iter().collect()
    }

    /// The directory part (all but the last component); empty for a top-level name.
    pub fn parent(&self) -> RelPath {
        let n = self.components.len().saturating_sub(1);
        RelPath {
            components: self.components[..n].to_vec(),
        }
    }

    /// The same path with `suffix` appended to the file name. `suffix` must be a fixed
    /// string of our own (no separators), so the result stays as safe as `self`.
    pub(crate) fn with_suffix(&self, suffix: &str) -> RelPath {
        let mut components = self.components.clone();
        if let Some(last) = components.last_mut() {
            last.push_str(suffix);
        }
        RelPath { components }
    }

    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }
}

fn unsafe_path(raw: &str, why: &str) -> Error {
    // Show a bounded, escaped prefix: names come from untrusted archives.
    let shown: String = raw
        .chars()
        .take(80)
        .flat_map(char::escape_default)
        .collect();
    Error::UnsafePath(format!("{why}: {shown}"))
}

const WINDOWS_RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Windows-only rules for one component: reserved device names (with or without an
/// extension), trailing dot or space, and the characters `<>:"|?*` plus control characters.
pub fn check_windows_component(c: &str) -> Result<()> {
    if c.ends_with('.') || c.ends_with(' ') {
        return Err(unsafe_path(c, "trailing dot or space"));
    }
    if c.chars()
        .any(|ch| ch.is_control() || "<>:\"|?*".contains(ch))
    {
        return Err(unsafe_path(c, "character not allowed on Windows"));
    }
    let stem = c.split('.').next().unwrap_or(c).trim_end();
    if WINDOWS_RESERVED
        .iter()
        .any(|r| r.eq_ignore_ascii_case(stem))
    {
        return Err(unsafe_path(c, "reserved device name"));
    }
    Ok(())
}

/// Sanitises an archive entry name, applying the Windows rules only on Windows.
pub fn sanitize_entry_path(raw: &str) -> Result<RelPath> {
    sanitize_entry_path_with(raw, cfg!(windows))
}

/// Like [`sanitize_entry_path`] with the Windows rules chosen explicitly (for tests).
///
/// Rules: `\` is treated as `/`; `.` and empty components are dropped (`a//b` is `a/b`);
/// rejected are an empty result, NUL bytes, a leading `/` (which also covers UNC paths), a
/// drive prefix such as `C:` or `C:x`, **any** `..` component (never stripped), more than
/// 4096 bytes in total and more than 255 bytes in a component.
pub fn sanitize_entry_path_with(raw: &str, windows_rules: bool) -> Result<RelPath> {
    if raw.contains('\0') {
        return Err(unsafe_path(raw, "NUL byte"));
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(unsafe_path(raw, "path too long"));
    }
    let norm = raw.replace('\\', "/");
    if norm.starts_with('/') {
        return Err(unsafe_path(raw, "absolute or UNC path"));
    }
    let mut components = Vec::new();
    for (i, c) in norm.split('/').enumerate() {
        match c {
            "" | "." => continue,
            ".." => return Err(unsafe_path(raw, "parent directory component")),
            _ => {}
        }
        let b = c.as_bytes();
        if i == 0 && b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return Err(unsafe_path(raw, "drive prefix"));
        }
        if c.len() > MAX_COMPONENT_BYTES {
            return Err(unsafe_path(raw, "component too long"));
        }
        if windows_rules {
            check_windows_component(c)?;
        }
        components.push(c.to_string());
    }
    if components.is_empty() {
        return Err(unsafe_path(raw, "empty path"));
    }
    Ok(RelPath { components })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(raw: &str) -> String {
        sanitize_entry_path_with(raw, false)
            .unwrap()
            .to_unix_string()
    }
    fn bad(raw: &str, windows: bool) {
        let r = sanitize_entry_path_with(raw, windows);
        assert!(matches!(r, Err(Error::UnsafePath(_))), "{raw:?} gave {r:?}");
    }

    #[test]
    fn benign_names_pass_and_normalise() {
        assert_eq!(ok("a/b.txt"), "a/b.txt");
        assert_eq!(ok("./a"), "a");
        assert_eq!(ok("a//b"), "a/b");
        assert_eq!(ok("a/./b"), "a/b");
        assert_eq!(ok("dir/"), "dir");
        assert_eq!(ok("a\\b\\c"), "a/b/c");
        assert_eq!(
            ok("caf\u{e9}/\u{65e5}\u{672c}.txt"),
            "caf\u{e9}/\u{65e5}\u{672c}.txt"
        );
        assert_eq!(ok("...hidden"), "...hidden");
        assert_eq!(ok(&"x".repeat(255)), "x".repeat(255));
    }

    #[test]
    fn parent_components_are_rejected_never_stripped() {
        for r in [
            "../x",
            "a/../../x",
            "a/..",
            "..",
            "a\\..\\..\\x",
            "a/b/../c",
        ] {
            bad(r, false);
        }
    }

    #[test]
    fn absolute_unc_and_drive_paths_are_rejected() {
        for r in [
            "/etc/passwd",
            "\\\\srv\\share\\x",
            "//srv/x",
            "C:\\x",
            "C:x",
            "c:/x",
            "Z:",
        ] {
            bad(r, false);
        }
        // A colon later in the name is not a drive prefix on non-Windows rules.
        assert_eq!(ok("a/C:x"), "a/C:x");
    }

    #[test]
    fn empty_nul_and_length_limits() {
        for r in ["", "/", ".", "./.", "//", "a\0b", "\0"] {
            bad(r, false);
        }
        bad(&"x".repeat(256), false);
        bad(&format!("{}/{}", "a".repeat(2000), "b".repeat(2200)), false);
        bad(&"a/".repeat(2500), false);
    }

    #[test]
    fn windows_reserved_names() {
        for r in [
            "CON",
            "con.txt",
            "a/aux/b",
            "NUL.tar.gz",
            "Com1",
            "lpt9.x",
            "a/PRN",
        ] {
            bad(r, true);
            assert!(
                sanitize_entry_path_with(r, false).is_ok(),
                "{r:?} is fine elsewhere"
            );
        }
        assert!(sanitize_entry_path_with("console", true).is_ok());
        assert!(sanitize_entry_path_with("COM10", true).is_ok());
    }

    #[test]
    fn windows_trailing_dot_space_and_bad_chars() {
        for r in [
            "trailing.",
            "dir /x",
            "file:stream",
            "a<b",
            "a|b",
            "q?",
            "s*",
            "t\"u",
            "c\u{1}d",
        ] {
            bad(r, true);
        }
        assert!(sanitize_entry_path_with("ok name.txt", true).is_ok());
    }

    #[test]
    fn rel_path_helpers() {
        let p = sanitize_entry_path_with("a/b/c.txt", false).unwrap();
        assert_eq!(p.parent().to_unix_string(), "a/b");
        assert_eq!(p.components().len(), 3);
        assert!(sanitize_entry_path_with("top", false)
            .unwrap()
            .parent()
            .is_empty());
        assert_eq!(
            p.to_path_buf(),
            std::path::PathBuf::from("a").join("b").join("c.txt")
        );
    }

    #[test]
    fn error_messages_are_escaped_and_bounded() {
        let e = sanitize_entry_path_with(&format!("../{}\u{1b}[31m", "x".repeat(500)), false)
            .unwrap_err();
        let m = e.to_string();
        assert!(m.len() < 300 && !m.contains('\u{1b}'), "{m}");
    }
}
