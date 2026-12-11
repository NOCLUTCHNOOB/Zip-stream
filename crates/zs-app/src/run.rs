//! Doing what the user chose.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zs_engine::{
    extract_folder, find_archives, open, open_file, parse_input, CancellationToken, Connections,
    DownloadRequest, Error, ExtractReport, ExtractRequest, Fingerprint, FolderStep, Input, Opened,
    Password, ProgressSink, Settings, Url,
};

use crate::explain::{explain, Failure};
use crate::look::Action;
use crate::progress::Progress;
use crate::tidy_input;
use crate::unfinished::{Saved, Unfinished};

/// A password as it arrives from the window. It never prints, and it has no `Serialize`, so it
/// cannot reach the unfinished list or a log by accident.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

impl Secret {
    fn password(&self) -> Option<Password> {
        (!self.0.is_empty()).then(|| Password::new(&self.0))
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Job {
    pub input: String,
    pub action: Action,
    /// A folder to extract into, or the file to download to.
    pub dest: String,
    /// Replace files that are already there.
    pub replace: bool,
    /// Carry on with an unfinished run: never throw its progress away.
    #[serde(default)]
    pub resume: bool,
    /// Extra disk space (bytes) that may keep data for continuing big zstd files in a zip.
    /// `None`: the default.
    #[serde(default)]
    pub extra_space: Option<u64>,
    /// Connections to use; `None` or 0: chosen automatically.
    #[serde(default)]
    pub connections: Option<usize>,
    /// Download speed limit in bytes per second; `None` or 0: none.
    #[serde(default)]
    pub max_rate: Option<u64>,
    /// For a protected zip. Used for this run only; never saved.
    #[serde(default)]
    pub password: Option<Secret>,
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
    run_from(job, None, cancel, progress).await
}

async fn open_link(
    url: &Url,
    settings: &Settings,
    cancel: CancellationToken,
    before: Option<&Fingerprint>,
) -> Result<Opened, Failure> {
    let mut opened = open(url, settings, cancel).await.map_err(|e| explain(&e))?;
    if let Some(before) = before {
        opened.continue_from(before).await.map_err(|e| match e {
            Error::RemoteChanged => Failure::plain(
                "That link is for a different file than the unfinished one. Get the link for \
                 the same file, or choose another place.",
            ),
            e => explain(&e),
        })?;
    }
    Ok(opened)
}

/// `before` describes the file that unfinished data at the destination came from.
async fn run_from(
    job: Job,
    before: Option<Fingerprint>,
    cancel: CancellationToken,
    progress: Arc<Progress>,
) -> Result<Done, Failure> {
    // "Replace" on a new run means start over; on a resumed one it only lets files that
    // are in the way be replaced.
    let start_over = job.replace && !job.resume;
    let before = before.filter(|_| !start_over);
    let defaults = Settings::default();
    let settings = Settings {
        extra_space: job.extra_space.unwrap_or(defaults.extra_space),
        connections: match job.connections {
            Some(n) if n > 0 => Connections::Fixed(n.min(64)),
            _ => Connections::Auto,
        },
        max_rate: job.max_rate.unwrap_or(0),
        ..defaults
    };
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
            overwrite: start_over,
            replace: job.replace,
            // An unfinished file must not look like a finished one.
            partial_suffix: true,
            ..DownloadRequest::new(&dest)
        };
        let opened = open_link(&url, &settings, cancel, before.as_ref()).await?;
        progress.attach(opened.control());
        opened.download(request, sink).await.map_err(fail)?;
        let name = dest.file_name().unwrap_or_default().to_string_lossy();
        return Ok(Done {
            headline: format!("Downloaded {name}"),
            folder: parent_or_self(&dest),
            complete: true,
            notes: progress.take_warnings(),
        });
    }

    let request = ExtractRequest {
        restart: start_over,
        overwrite: job.replace,
        password: job.password.as_ref().and_then(Secret::password),
        ..ExtractRequest::new(&dest)
    };
    let opened = match input {
        Input::Link(url) => open_link(&url, &settings, cancel, before.as_ref()).await?,
        Input::Path(path) if path.is_dir() => {
            return run_folder(&path, &request, &settings, cancel, progress).await
        }
        Input::Path(path) => open_file(&path, &settings, cancel).map_err(fail)?,
    };
    progress.attach(opened.control());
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

/// [`run`], keeping `saved` up to date so that it can be continued after the app closes.
pub async fn run_tracked(
    job: Job,
    cancel: CancellationToken,
    progress: Arc<Progress>,
    saved: &Saved,
) -> Result<Done, Failure> {
    // Not a folder run: its archives are continued by running the folder again.
    if tidy_input(&job.input).is_empty() || Path::new(tidy_input(&job.input)).is_dir() {
        return run(job, cancel, progress).await;
    }
    let mut item = Unfinished::of(&job);
    let before = saved.get(&item);
    let fingerprint = before
        .as_ref()
        .filter(|b| b.resumable() && (job.resume || !job.replace))
        .and_then(|b| b.fingerprint.clone());
    item.fingerprint.clone_from(&fingerprint);
    saved.put(item.clone());
    progress.remember(saved.clone(), item.clone());
    let mut result = {
        let work = run_from(job, fingerprint, cancel, progress.clone());
        tokio::pin!(work);
        // Written down as it goes: the app can be closed at any moment.
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                result = &mut work => break result,
                _ = tick.tick() => progress.checkpoint(),
            }
        }
    };
    progress.checkpoint();
    // A new link may have been given on the way.
    let now = saved.get(&item).unwrap_or_else(|| item.clone());
    match &mut result {
        Ok(_) => saved.remove(&now),
        Err(failure) => {
            // Nothing was fetched: whatever was remembered before is still the better
            // record (this link may be dead or for another file).
            match before {
                Some(before) if progress.fetched() == 0 => saved.put(before),
                _ => {}
            }
            if now.resumable() {
                failure.can_resume = true;
                if failure.stopped && now.action == Action::Extract {
                    failure.kept = crate::unfinished::kept_inside_file(Path::new(&now.dest));
                }
            } else {
                saved.remove(&now);
            }
        }
    }
    result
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
