//! The three commands: turn arguments into engine calls and print what happened. Everything
//! here returns `zs_engine::Result`; `main` maps it to an exit code.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use zs_engine::{
    container_name, default_out_name, open, parse_url, scrub, CancellationToken, DownloadRequest,
    ExtractRequest, ProgressSink, Result, Settings,
};

use crate::cli::{ExtractArgs, GetArgs, ProbeArgs};
use crate::progress::CliProgress;

fn new_progress() -> (Arc<CliProgress>, Arc<dyn ProgressSink>) {
    let progress = CliProgress::new(std::io::stderr().is_terminal());
    let sink: Arc<dyn ProgressSink> = progress.clone();
    (progress, sink)
}

pub async fn probe(args: ProbeArgs, cancel: CancellationToken) -> Result<()> {
    let url = parse_url(&args.url)?;
    println!("url: {}", scrub(url.as_str()));
    let settings = Settings {
        no_proxy: args.no_proxy,
        ..Settings::default()
    };
    let found = open(&url, &settings, cancel).await?.inspect().await;
    println!("container: {}", container_name(found.container));
    if let Some(n) = found.total_len {
        println!("size: {n}");
    }
    if found.ranged {
        println!("etag: {}", found.etag.as_deref().unwrap_or("-"));
        println!(
            "last-modified: {}",
            found.last_modified.as_deref().unwrap_or("-")
        );
        println!("ranges: yes");
        if let Some(zip) = found.zip {
            let zip = zip?;
            println!("entries: {}", zip.entries);
            println!("compressed: {}", zip.compressed);
            println!("uncompressed: {}", zip.uncompressed);
        }
    } else {
        println!("ranges: no (server answered 200)");
    }
    println!("requests: {}", found.requests);
    Ok(())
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
    let url = parse_url(&args.url)?;
    let job = open(&url, &settings, cancel)
        .await?
        .prepare_extract()
        .await?;
    let (progress, sink) = new_progress();
    let request = ExtractRequest {
        dest: args.dest,
        restart: args.restart,
        verify: args.verify,
        durable: args.durable,
        check_space: !args.no_space_check,
    };
    let result = job.run(request, sink).await;
    progress.finish();
    let report = result?;
    println!(
        "extracted {} files, {} dirs ({} skipped, {} resumed), {} bytes, {} requests",
        report.files,
        report.dirs,
        report.skipped,
        report.resumed_files,
        report.bytes_written,
        report.requests
    );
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
