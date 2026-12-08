//! Doing what the user chose.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use zs_engine::{
    extract_folder, find_archives, open, open_file, parse_input, CancellationToken,
    DownloadRequest, Error, ExtractReport, ExtractRequest, FolderStep, Input, ProgressSink,
    Settings,
};

use crate::explain::{explain, Failure};
use crate::look::Action;
use crate::progress::Progress;
use crate::tidy_input;

#[derive(Clone, Debug, Deserialize)]
pub struct Job {
    pub input: String,
    pub action: Action,
    /// A folder to extract into, or the file to download to.
    pub dest: String,
    /// Replace files that are already there.
    pub replace: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Done {
    pub headline: String,
    /// The folder to open to see the result.
    pub folder: PathBuf,
    /// False when part of a folder run was not extracted.
    pub complete: bool,
    /// Per-archive problems and warnings (skipped links and the like).
    pub notes: Vec<String>,
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn headline(r: &ExtractReport) -> String {
    format!("Extracted {}", count(r.files, "file", "files"))
}

fn dest_path(dest: &str) -> Result<PathBuf, Failure> {
    let dest = tidy_input(dest);
    let path = PathBuf::from(dest);
    // A relative path would land wherever the app happened to be started from.
    if dest.is_empty() || !path.is_absolute() {
        return Err(Failure::plain(
            "Choose where to save: use a full folder path.",
        ));
    }
    Ok(path)
}

fn parent_or_self(p: &Path) -> PathBuf {
    p.parent().unwrap_or(p).to_path_buf()
}

pub async fn run(
    job: Job,
    cancel: CancellationToken,
    progress: Arc<Progress>,
) -> Result<Done, Failure> {
    let settings = Settings::default();
    let dest = dest_path(&job.dest)?;
    let input = parse_input(tidy_input(&job.input)).map_err(|e| explain(&e))?;
    let sink: Arc<dyn ProgressSink> = progress.clone();
    let fail = |e: Error| explain(&e);

    if job.action == Action::Download {
        let Input::Link(url) = input else {
            return Err(Failure::plain("Only links can be downloaded."));
        };
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| fail(e.into()))?;
        }
        let request = DownloadRequest {
            overwrite: job.replace,
            // An unfinished file must not look like a finished one.
            partial_suffix: true,
            ..DownloadRequest::new(&dest)
        };
        open(&url, &settings, cancel)
            .await
            .map_err(fail)?
            .download(request, sink)
            .await
            .map_err(fail)?;
        let name = dest.file_name().unwrap_or_default().to_string_lossy();
        return Ok(Done {
            headline: format!("Downloaded {name}"),
            folder: parent_or_self(&dest),
            complete: true,
            notes: progress.take_warnings(),
        });
    }

    let request = ExtractRequest {
        restart: job.replace,
        ..ExtractRequest::new(&dest)
    };
    let opened = match input {
        Input::Link(url) => open(&url, &settings, cancel).await.map_err(fail)?,
        Input::Path(path) if path.is_dir() => {
            return run_folder(&path, &request, &settings, cancel, progress).await
        }
        Input::Path(path) => open_file(&path, &settings, cancel).map_err(fail)?,
    };
    let report = opened
        .prepare_extract()
        .await
        .map_err(fail)?
        .run(request, sink)
        .await
        .map_err(fail)?;
    Ok(Done {
        headline: headline(&report),
        folder: dest,
        complete: true,
        notes: progress.take_warnings(),
    })
}

async fn run_folder(
    folder: &Path,
    request: &ExtractRequest,
    settings: &Settings,
    cancel: CancellationToken,
    progress: Arc<Progress>,
) -> Result<Done, Failure> {
    let items = find_archives(folder).map_err(|e| explain(&e))?;
    let total = items.len();
    let sink = {
        let progress = progress.clone();
        move || progress.clone() as Arc<dyn ProgressSink>
    };
    let notes = progress.clone();
    let summary = extract_folder(
        items,
        request,
        settings,
        cancel,
        sink,
        move |step| match step {
            FolderStep::Started {
                number,
                total,
                archive,
                ..
            } => notes.next_archive(format!("{number} of {total}: {}", file_name(archive))),
            FolderStep::NotEmpty { archive } => notes.warn(&format!(
                "{}: not extracted, its folder already has files",
                file_name(archive)
            )),
            FolderStep::Failed { archive, error } => notes.warn(&format!(
                "{}: {}",
                file_name(archive),
                explain(error).message
            )),
            FolderStep::Extracted(_) => {}
        },
    )
    .await
    .map_err(|e| explain(&e))?;
    let complete = summary.extracted == total;
    Ok(Done {
        headline: if complete {
            format!("Extracted {}", count(total as u64, "archive", "archives"))
        } else {
            format!("Extracted {} of {total} archives", summary.extracted)
        },
        folder: request.dest.clone(),
        complete,
        notes: progress.take_warnings(),
    })
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}
