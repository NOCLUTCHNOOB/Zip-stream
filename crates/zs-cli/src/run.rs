//! The three commands: turn arguments into engine calls and print what happened. Everything
//! here returns `zs_engine::Result`; `main` maps it to an exit code.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use zs_engine::{
    container_name, default_out_name, find_archives, holds_other_files, open, open_file,
    parse_input, parse_url, scrub, CancellationToken, DownloadRequest, Error, ExtractReport,
    ExtractRequest, FolderItem, Input, Opened, ProgressSink, Result, Settings,
};

use crate::cli::{ExtractArgs, GetArgs, ProbeArgs};
use crate::progress::CliProgress;

fn new_progress() -> (Arc<CliProgress>, Arc<dyn ProgressSink>) {
    let progress = CliProgress::new(std::io::stderr().is_terminal());
    let sink: Arc<dyn ProgressSink> = progress.clone();
    (progress, sink)
}

pub async fn probe(args: ProbeArgs, cancel: CancellationToken) -> Result<()> {
    let settings = Settings {
        no_proxy: args.no_proxy,
        ..Settings::default()
    };
    let opened = match parse_input(&args.source)? {
        Input::Link(url) => {
            println!("url: {}", scrub(url.as_str()));
            open(&url, &settings, cancel).await?
        }
        Input::Path(path) => {
            println!("file: {}", path.display());
            open_file(&path, &settings, cancel)?
        }
    };
    let found = opened.inspect().await;
    println!("container: {}", container_name(found.container));
    if let Some(n) = found.total_len {
        println!("size: {n}");
    }
    if !found.local {
        if found.ranged {
            println!("etag: {}", found.etag.as_deref().unwrap_or("-"));
            println!(
                "last-modified: {}",
                found.last_modified.as_deref().unwrap_or("-")
            );
            println!("ranges: yes");
        } else {
            println!("ranges: no (server answered 200)");
        }
    }
    if let Some(zip) = found.zip {
        let zip = zip?;
        println!("entries: {}", zip.entries);
        println!("compressed: {}", zip.compressed);
        println!("uncompressed: {}", zip.uncompressed);
    }
    if !found.local {
        println!("requests: {}", found.requests);
    }
    Ok(())
}

fn extract_request(args: &ExtractArgs, dest: PathBuf) -> ExtractRequest {
    ExtractRequest {
        dest,
        restart: args.restart,
        verify: args.verify,
        durable: args.durable,
        check_space: !args.no_space_check,
    }
}

/// Plans, extracts and shows progress for one opened archive.
async fn extract_one(opened: Opened, request: ExtractRequest) -> Result<()> {
    let local = opened.is_local();
    let job = opened.prepare_extract().await?;
    let (progress, sink) = new_progress();
    let result = job.run(request, sink).await;
    progress.finish();
    print_report(&result?, local);
    Ok(())
}

fn print_report(report: &ExtractReport, local: bool) {
    // Requests are a property of downloads; for a local file they mean nothing to a user.
    let requests = if local {
        String::new()
    } else {
        format!(", {} requests", report.requests)
    };
    println!(
        "extracted {} files, {} dirs ({} skipped, {} resumed), {} bytes{requests}",
        report.files, report.dirs, report.skipped, report.resumed_files, report.bytes_written
    );
}

pub async fn extract(args: ExtractArgs, cancel: CancellationToken) -> Result<()> {
    let settings = Settings {
        connections: args.connections,
        block_size: args.block_size,
        window_bytes: args.window,
        decode_threads: args.decode_threads,
        no_proxy: args.no_proxy,
    };
    settings.validate()?;
    let opened = match parse_input(&args.source)? {
        Input::Link(url) => open(&url, &settings, cancel).await?,
        Input::Path(path) if path.is_dir() => {
            return extract_folder(&path, &args, &settings, cancel).await
        }
        Input::Path(path) => open_file(&path, &settings, cancel)?,
    };
    let request = extract_request(&args, args.dest.clone());
    extract_one(opened, request).await
}

/// One archive failing does not stop the others; only Ctrl-C does. Success means every
/// archive was extracted by this run.
async fn extract_folder(
    folder: &Path,
    args: &ExtractArgs,
    settings: &Settings,
    cancel: CancellationToken,
) -> Result<()> {
    let items = find_archives(folder)?;
    let total = items.len();
    if total == 0 {
        return Err(Error::Unsupported(format!(
            "no archives found directly inside {}",
            folder.display()
        )));
    }
    let (mut done, mut skipped, mut failed) = (0, 0, 0);
    for (
        n,
        FolderItem {
            archive,
            folder_name,
        },
    ) in items.into_iter().enumerate()
    {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let dest = args.dest.join(folder_name);
        println!(
            "[{}/{total}] {} -> {}",
            n + 1,
            archive.display(),
            dest.display()
        );
        if !args.restart && holds_other_files(&dest) {
            println!("not extracted: the folder already has files (--restart overwrites them)");
            skipped += 1;
            continue;
        }
        let result = match open_file(&archive, settings, cancel.clone()) {
            Ok(opened) => extract_one(opened, extract_request(args, dest)).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => done += 1,
            Err(e) if cancel.is_cancelled() => return Err(e),
            Err(e) => {
                eprintln!("error: {}: {}", archive.display(), scrub(&e.to_string()));
                failed += 1;
            }
        }
    }
    println!("archives: {done} extracted, {skipped} skipped, {failed} failed");
    if skipped + failed > 0 {
        return Err(Error::Io(std::io::Error::other(format!(
            "{} of {total} archives were not extracted",
            skipped + failed
        ))));
    }
    Ok(())
}

pub async fn get(args: GetArgs, cancel: CancellationToken) -> Result<()> {
    let settings = Settings {
        connections: args.connections,
        block_size: args.block_size,
        no_proxy: args.no_proxy,
        ..Settings::default()
    };
    settings.validate()?;
    let url = parse_url(&args.url)?;
    let request = DownloadRequest {
        out: args
            .out
            .unwrap_or_else(|| PathBuf::from(default_out_name(&url))),
        overwrite: args.overwrite,
        partial_suffix: args.partial_suffix,
        crc32: args.crc32,
    };
    let opened = open(&url, &settings, cancel).await?;
    let (progress, sink) = new_progress();
    let result = opened.download(request, sink).await;
    progress.finish();
    let report = result?;
    println!(
        "downloaded {} bytes ({} blocks, {} resumed)",
        report.bytes, report.blocks, report.resumed_blocks
    );
    Ok(())
}
