//! "What is this, what can be done with it, and where would it go?"

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zs_engine::{
    default_folder_name, default_out_name, find_archives, holds_other_files, open, open_file,
    parse_input, CancellationToken, Container, Input, Opened, Settings, Url,
};

use crate::explain::{explain, Failure};
use crate::tidy_input;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Extract,
    Download,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Link,
    File,
    Folder,
}

#[derive(Clone, Debug, Serialize)]
pub struct Found {
    pub kind: Kind,
    pub name: String,
    /// "Zip archive", "File", ...
    pub format: String,
    pub size: Option<u64>,
    /// Entries and unpacked size, where they can be known beforehand (zip).
    pub files: Option<u64>,
    pub unpacked: Option<u64>,
    /// Some files need a password to extract.
    pub encrypted: bool,
    /// For a folder: the archives that would be extracted.
    pub archives: Vec<String>,
    /// What can be done; the first is the default.
    pub actions: Vec<Action>,
    /// Something to know first, e.g. why it can't be extracted.
    pub note: Option<String>,
    /// Suggested places. Neither holds anything that would be in the way.
    pub extract_to: String,
    pub download_to: String,
}

fn format_name(c: Container) -> &'static str {
    match c {
        Container::Zip => "Zip archive",
        Container::SevenZ => "7z archive",
        Container::Rar4 | Container::Rar5 => "RAR archive",
        Container::Gzip => "Gzip-compressed file",
        Container::Zstd => "Zstandard-compressed file",
        Container::Xz => "Xz-compressed file",
        Container::Bzip2 => "Bzip2-compressed file",
        Container::Tar => "Tar archive",
        Container::Raw => "File",
    }
}

/// The link's last path segment, percent-decoded if that still gives a plain file name.
pub(crate) fn link_file_name(url: &Url) -> String {
    let raw = default_out_name(url);
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    match String::from_utf8(out) {
        Ok(name) if is_plain_name(&name) => name,
        _ if is_plain_name(&raw) => raw,
        _ => "download".to_string(),
    }
}

/// The name a server suggests, made safe to use as a file name here: characters Windows does
/// not allow become `_`. `None` if nothing usable is left.
fn server_file_name(raw: &str) -> Option<String> {
    let swapped: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || r#"/\:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let name = swapped.trim().trim_end_matches(['.', ' ']).to_string();
    is_plain_name(&name).then_some(name)
}

/// Safe as a file name on Windows as well as elsewhere.
fn is_plain_name(n: &str) -> bool {
    let stem = n.split('.').next().unwrap_or(n).trim().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    !n.is_empty()
        && n != "."
        && n != ".."
        && n.len() <= 200
        && !device
        && !n.ends_with(['.', ' '])
        && !n.contains(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c))
}

/// `dir/name`, or `dir/name (2)`, ... : the first one for which `taken` says no.
fn free_path(dir: &Path, name: &str, keep_ext: bool, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if keep_ext && dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let mut path = dir.join(name);
    let mut n = 2;
    while taken(&path) && n < 1000 {
        path = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    path
}

/// A folder to extract into. One with an unfinished run of ours is offered again, to resume.
fn free_folder(parent: &Path, name: &str) -> String {
    free_path(parent, name, false, |p| p.is_file() || holds_other_files(p))
        .to_string_lossy()
        .into_owned()
}

/// A file to download to. One with an unfinished download (`.zsj`) is offered again.
fn free_file(parent: &Path, name: &str) -> String {
    // An unfinished download works on `.zsdl`, so anything at the name itself is in the way.
    free_path(parent, name, true, |p| p.exists())
        .to_string_lossy()
        .into_owned()
}

/// Where to save after the user picked `chosen` in a folder dialog, given the place that
/// was suggested before. Picking a folder with other things in it saves *into* it, under
/// the suggested name, so nothing is scattered among them.
pub fn place_in(chosen: &Path, suggested: &str, kind: Kind, action: Action) -> String {
    let name = Path::new(suggested)
        .file_name()
        .map_or_else(|| "download".into(), |n| n.to_string_lossy().into_owned());
    match action {
        Action::Download => free_file(chosen, &name),
        // Every archive of a folder run gets its own folder anyway.
        Action::Extract if kind == Kind::Folder || !holds_other_files(chosen) => {
            chosen.to_string_lossy().into_owned()
        }
        Action::Extract => free_folder(chosen, &name),
    }
}

/// `downloads` is where things from links go by default.
pub async fn look(
    input: &str,
    downloads: &Path,
    cancel: CancellationToken,
) -> Result<Found, Failure> {
    let settings = Settings::default();
    match parse_input(tidy_input(input)).map_err(|e| explain(&e))? {
        Input::Link(url) => {
            let opened = open(&url, &settings, cancel)
                .await
                .map_err(|e| explain(&e))?;
            let name = opened
                .server_name()
                .and_then(server_file_name)
                .unwrap_or_else(|| link_file_name(&url));
            let folder = default_folder_name(Path::new(&name));
            let mut found = describe(opened, Kind::Link, name.clone()).await?;
            found.extract_to = free_folder(downloads, &folder);
            found.download_to = free_file(downloads, &name);
            Ok(found)
        }
        Input::Path(path) if path.is_dir() => folder(&path),
        Input::Path(path) => {
            let opened = open_file(&path, &settings, cancel).map_err(|e| explain(&e))?;
            let name = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            let parent = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            let mut found = describe(opened, Kind::File, name).await?;
            found.extract_to = free_folder(parent, &default_folder_name(&path));
            Ok(found)
        }
    }
}

async fn describe(opened: Opened, kind: Kind, name: String) -> Result<Found, Failure> {
    let blocked = opened.check_extractable().err();
    let seen = opened.inspect().await;
    let mut found = Found {
        kind,
        name,
        format: format_name(seen.container).to_string(),
        size: seen.total_len,
        files: None,
        unpacked: None,
        encrypted: false,
        archives: Vec::new(),
        actions: Vec::new(),
        note: None,
        extract_to: String::new(),
        download_to: String::new(),
    };
    // Why it cannot be extracted, if it cannot.
    let mut why_not = None;
    if let Some(e) = blocked {
        // For a plain file there is nothing to explain: downloading it is the normal thing.
        if seen.container != Container::Raw {
            why_not = Some(explain(&e).message);
        } else if kind == Kind::File {
            why_not = Some("This isn't an archive ZipStream can open.".to_string());
        }
    } else {
        match seen.zip {
            Some(Ok(zip)) => {
                found.files = Some(zip.entries);
                found.unpacked = Some(zip.uncompressed);
                found.encrypted = zip.encrypted;
                found.actions.push(Action::Extract);
            }
            Some(Err(e)) => why_not = Some(explain(&e).message),
            None => {
                found.encrypted = seen.sevenz_encrypted || seen.rar_encrypted;
                found.actions.push(Action::Extract);
            }
        }
    }
    if kind == Kind::Link {
        found.actions.push(Action::Download);
        if !seen.ranged {
            why_not = why_not.or(Some(
                "This server can't resume: if it's interrupted, it starts over.".to_string(),
            ));
        }
    }
    found.note = why_not;
    Ok(found)
}

fn folder(path: &Path) -> Result<Found, Failure> {
    let items = find_archives(path).map_err(|e| explain(&e))?;
    if items.is_empty() {
        return Err(Failure::plain(
            "There are no archives directly inside that folder.",
        ));
    }
    let name = path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let size = items
        .iter()
        .filter_map(|i| std::fs::metadata(&i.archive).ok())
        .map(|m| m.len())
        .sum();
    Ok(Found {
        kind: Kind::Folder,
        name,
        format: "Folder".into(),
        size: Some(size),
        files: None,
        unpacked: None,
        encrypted: false,
        archives: items
            .iter()
            .filter_map(|i| i.archive.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .collect(),
        actions: vec![Action::Extract],
        note: Some("Each archive gets its own folder.".into()),
        extract_to: path.to_string_lossy().into_owned(),
        download_to: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_links_are_readable_and_safe() {
        let n = |s: &str| link_file_name(&Url::parse(s).unwrap());
        assert_eq!(n("http://h/My%20Photos.zip?t=1"), "My Photos.zip");
        assert_eq!(n("http://h/%E2%9C%93.txt"), "\u{2713}.txt");
        // Decoding must not create a path, a device name or a hidden extension.
        assert_eq!(n("http://h/..%2F..%2Fevil"), "..%2F..%2Fevil");
        assert_eq!(n("http://h/a%00.exe"), "a%00.exe");
        assert_eq!(n("http://h/CON.zip"), "download");
        assert_eq!(n("http://h/"), "download");
    }

    #[test]
    fn a_picked_folder_is_not_scattered_into() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        let here = p.to_string_lossy().into_owned();
        let pick = |a| place_in(p, "/old/photos", Kind::Link, a);
        assert_eq!(pick(Action::Extract), here);
        std::fs::write(p.join("other"), b"x").unwrap();
        assert_eq!(pick(Action::Extract), p.join("photos").to_string_lossy());
        assert_eq!(
            place_in(p, "/old/photos", Kind::Folder, Action::Extract),
            here
        );
        assert_eq!(pick(Action::Download), p.join("photos").to_string_lossy());
    }

    #[test]
    fn suggestions_avoid_what_is_already_there() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::write(p.join("a.zip"), b"x").unwrap();
        assert!(free_file(p, "a.zip").ends_with("a (2).zip"));
        assert!(free_file(p, "b.zip").ends_with("b.zip"));
        // An unfinished download is continued under the same name.
        std::fs::write(p.join("b.zip.zsj"), b"x").unwrap();
        std::fs::write(p.join("b.zip.zsdl"), b"x").unwrap();
        assert!(free_file(p, "b.zip").ends_with("b.zip"));

        std::fs::create_dir(p.join("f")).unwrap();
        assert!(free_folder(p, "f").ends_with("f"), "empty folders are fine");
        std::fs::write(p.join("f/x"), b"x").unwrap();
        assert!(free_folder(p, "f").ends_with("f (2)"));
        std::fs::create_dir(p.join("f/.zipstream")).unwrap();
        assert!(free_folder(p, "f").ends_with("f"), "resume");
    }
}
