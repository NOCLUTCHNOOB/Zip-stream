//! Every archive in a folder, each into a folder of its own.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zs_core::{Error, ProgressSink, Result};
use zs_sink::{sanitize_entry_path, JOURNAL_DIR};
use zs_zip::ExtractReport;

use crate::{open_file, ExtractRequest, Settings};

/// Chosen by name, not by content: Word, Excel, APK and JAR files are zips too, and nobody
/// wants a folder run to unpack them. Longer endings come first.
const ENDINGS: &[&str] = &[
    ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".tzst", ".tbz2", ".zip", ".7z",
    ".rar", ".tar", ".gz", ".xz", ".zst", ".bz2",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderItem {
    pub archive: PathBuf,
    /// Name of the folder to extract it into: the file name without its archive ending.
    pub folder_name: String,
}

fn stem_of(file_name: &str) -> Option<&str> {
    ENDINGS.iter().find_map(|end| {
        let cut = file_name.len().checked_sub(end.len())?;
        let tail = file_name.get(cut..)?;
        tail.eq_ignore_ascii_case(end).then(|| &file_name[..cut])
    })
}

/// A folder name for the archive at `path`; also usable as the default destination for a
/// single archive.
pub fn default_folder_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = stem_of(&name).unwrap_or(&name);
    let usable = !stem.is_empty()
        && !stem.contains(['/', '\\'])
        && !stem.eq_ignore_ascii_case(JOURNAL_DIR)
        && sanitize_entry_path(stem).is_ok_and(|r| r.to_unix_string() == stem);
    if usable {
        stem.to_string()
    } else {
        "archive".to_string()
    }
}

/// The archives directly inside `dir` (not in its subfolders), sorted by name.
pub fn find_archives(dir: &Path) -> Result<Vec<FolderItem>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let named_like_one = path
            .file_name()
            .is_some_and(|n| stem_of(&n.to_string_lossy()).is_some());
        if named_like_one && path.is_file() {
            paths.push(path);
        }
    }
    paths.sort();
    // `a.zip` and `a.7z` must not share a folder (compared without case, for Windows/macOS).
    let mut taken = HashSet::new();
    let items = paths
        .into_iter()
        .map(|archive| {
            let base = default_folder_name(&archive);
            let mut folder_name = base.clone();
            let mut n = 2;
            while !taken.insert(folder_name.to_lowercase()) {
                folder_name = format!("{base} ({n})");
                n += 1;
            }
            FolderItem {
                archive,
                folder_name,
            }
        })
        .collect();
    Ok(items)
}

/// Whether `dest` already holds files and has no resume journal. A folder run leaves such an
/// archive alone. It cannot tell whether the files are a complete earlier extraction (7z and
/// RAR keep no journal), so it must report the archive as not extracted, never as done.
pub fn holds_other_files(dest: &Path) -> bool {
    !dest.join(JOURNAL_DIR).exists()
        && std::fs::read_dir(dest).is_ok_and(|mut entries| entries.next().is_some())
}

/// What happens during [`extract_folder`], for display.
pub enum FolderStep<'a> {
    Started {
        number: usize,
        total: usize,
        archive: &'a Path,
        dest: &'a Path,
    },
    /// Left alone: its folder already has files.
    NotEmpty {
        archive: &'a Path,
    },
    Extracted(&'a ExtractReport),
    Failed {
        archive: &'a Path,
        error: &'a Error,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderSummary {
    pub extracted: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// Extracts each item into its folder under `request.dest`. One archive failing does not stop
/// the others; only cancelling does. `progress` is asked for a sink once per archive that is
/// really extracted.
pub async fn extract_folder(
    items: Vec<FolderItem>,
    request: &ExtractRequest,
    settings: &Settings,
    cancel: CancellationToken,
    mut progress: impl FnMut() -> Arc<dyn ProgressSink> + Send,
    mut step: impl FnMut(FolderStep<'_>) + Send,
) -> Result<FolderSummary> {
    let total = items.len();
    let mut summary = FolderSummary::default();
    for (n, item) in items.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let archive = item.archive.as_path();
        let dest = request.dest.join(&item.folder_name);
        step(FolderStep::Started {
            number: n + 1,
            total,
            archive,
            dest: &dest,
        });
        if !(request.restart || request.overwrite) && holds_other_files(&dest) {
            step(FolderStep::NotEmpty { archive });
            summary.skipped += 1;
            continue;
        }
        let one = ExtractRequest {
            dest,
            ..request.clone()
        };
        let result = match open_file(archive, settings, cancel.clone()) {
            Ok(opened) => match opened.prepare_extract().await {
                Ok(job) => job.run(one, progress()).await,
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        };
        match result {
            Ok(report) => {
                step(FolderStep::Extracted(&report));
                summary.extracted += 1;
            }
            Err(e) if cancel.is_cancelled() => return Err(e),
            Err(error) => {
                step(FolderStep::Failed {
                    archive,
                    error: &error,
                });
                summary.failed += 1;
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        let n = |s: &str| default_folder_name(Path::new(s));
        assert_eq!(n("/x/photos.zip"), "photos");
        assert_eq!(n("src.TAR.GZ"), "src");
        assert_eq!(n("data.csv.gz"), "data.csv");
        assert_eq!(n(".zip"), "archive");
        assert_eq!(n("...zip"), "archive");
        assert_eq!(n(".zipstream.zip"), "archive");
        assert_eq!(n("notes"), "notes");
    }

    #[test]
    fn only_archives_by_name_in_order_with_distinct_folders() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["b.zip", "A.7z", "a.zip", "report.docx", "app.apk", "x.txt"] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        std::fs::create_dir(dir.path().join("sub.zip")).unwrap();
        let found: Vec<(String, String)> = find_archives(dir.path())
            .unwrap()
            .into_iter()
            .map(|i| {
                (
                    i.archive
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    i.folder_name,
                )
            })
            .collect();
        let want = [("A.7z", "A"), ("a.zip", "a (2)"), ("b.zip", "b")];
        assert_eq!(
            found,
            want.map(|(a, b)| (a.to_string(), b.to_string())).to_vec()
        );
    }
}
