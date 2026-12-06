//! The two commands. Everything here returns `zs_core::Result`; `main` maps it to an exit code.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zs_core::{
    ByteRange, ByteStream, Config, Container, Error, ProgressSink, RangeSource, Result,
    SourceIdentity,
};
use zs_net::{probe_with, ClientOptions, ProbeOutcome};
use zs_sink::SinkOptions;
use zs_zip::{extract_zip, plan_zip, ExtractOptions, JournalOptions};

use crate::cli::{Connections, ExtractArgs, GetArgs, ProbeArgs, AUTO_MAX};
use crate::progress::CliProgress;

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

fn parse_url(s: &str) -> Result<reqwest::Url> {
    let u = reqwest::Url::parse(s).map_err(|e| Error::Unsupported(format!("invalid URL: {e}")))?;
    match u.scheme() {
        "http" | "https" => Ok(u),
        other => Err(Error::Unsupported(format!(
            "unsupported URL scheme: {other}"
        ))),
    }
}

fn container_name(c: Container) -> &'static str {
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

fn unsupported(c: Container) -> Error {
    if matches!(c, Container::Rar4 | Container::Rar5) {
        // Reached only when the `rar` feature is off: with it, RAR is routed to its extractor.
        return Error::Unsupported(
            "built without RAR support (rebuild with --features rar)".into(),
        );
    }
    Error::Unsupported(format!(
        "{} archives are not supported yet (no plan yet)",
        container_name(c)
    ))
}

/// Counts range requests, for `probe`.
struct Counting {
    inner: Arc<dyn RangeSource>,
    n: AtomicU64,
}

#[async_trait::async_trait]
impl RangeSource for Counting {
    fn identity(&self) -> &SourceIdentity {
        self.inner.identity()
    }
    async fn read_range(&self, range: ByteRange) -> Result<bytes::Bytes> {
        self.n.fetch_add(1, Ordering::SeqCst);
        self.inner.read_range(range).await
    }
    async fn read_suffix(&self, n: u64) -> Result<bytes::Bytes> {
        self.n.fetch_add(1, Ordering::SeqCst);
        self.inner.read_suffix(n).await
    }
    async fn open_full_stream(&self) -> Result<ByteStream> {
        self.inner.open_full_stream().await
    }
}

async fn do_probe(
    url: &reqwest::Url,
    cfg: &Config,
    no_proxy: bool,
    cancel: &CancellationToken,
) -> Result<ProbeOutcome> {
    let opts = ClientOptions {
        force_http1: false,
        no_proxy,
    };
    probe_with(url, cfg, opts, cancel).await
}

pub async fn probe(args: ProbeArgs, cancel: CancellationToken) -> Result<()> {
    let cfg = Config::default();
    let url = parse_url(&args.url)?;
    println!("url: {}", scrub(url.as_str()));
    match do_probe(&url, &cfg, args.no_proxy, &cancel).await? {
        ProbeOutcome::NoRange {
            container,
            total_len,
            ..
        } => {
            println!("container: {}", container_name(container));
            if let Some(n) = total_len {
                println!("size: {n}");
            }
            println!("ranges: no (server answered 200)");
            println!("requests: 1");
        }
        ProbeOutcome::Ranged {
            source, container, ..
        } => {
            let id = source.identity().clone();
            println!("container: {}", container_name(container));
            println!("size: {}", id.total_len);
            println!("etag: {}", id.etag.as_deref().unwrap_or("-"));
            println!(
                "last-modified: {}",
                id.last_modified.as_deref().unwrap_or("-")
            );
            println!("ranges: yes");
            let mut requests = 1;
            if container == Container::Zip {
                let counting = Counting {
                    inner: Arc::new(source),
                    n: AtomicU64::new(0),
                };
                let plan = plan_zip(&counting, &cfg).await?;
                requests += counting.n.load(Ordering::SeqCst);
                println!("entries: {}", plan.entries.len());
                println!("compressed: {}", plan.total_compressed);
                println!("uncompressed: {}", plan.total_uncompressed);
            }
            println!("requests: {requests}");
        }
    }
    Ok(())
}

pub async fn extract(args: ExtractArgs, cancel: CancellationToken) -> Result<()> {
    let mut cfg = Config {
        connections: args.connections.fixed_or(8),
        block_size: args.block_size,
        window_bytes: args.window,
        ..Config::default()
    };
    if let Some(t) = args.decode_threads {
        cfg.decode_threads = t;
    }
    cfg.validate()?;
    let url = parse_url(&args.url)?;
    tracing::info!("probing {}", scrub(url.as_str()));
    let outcome = do_probe(&url, &cfg, args.no_proxy, &cancel).await?;
    let container = match &outcome {
        ProbeOutcome::Ranged { container, .. } | ProbeOutcome::NoRange { container, .. } => {
            *container
        }
    };
    // Adaptive connections drive the streamed (Mode B) reader; ranged zip keeps a fixed count.
    let ranged_zip = matches!(outcome, ProbeOutcome::Ranged { .. }) && container == Container::Zip;
    if args.connections == Connections::Auto && !ranged_zip {
        cfg.connections = AUTO_MAX;
        cfg.adaptive_connections = true;
    }
    let progress = CliProgress::new(std::io::stderr().is_terminal());
    let sink: Arc<dyn ProgressSink> = progress.clone();
    let opts = ExtractOptions {
        cfg: cfg.clone(),
        dest: args.dest,
        sink: SinkOptions::default(),
        progress: sink,
        cancel,
        journal: Some(JournalOptions {
            restart: args.restart,
            verify: args.verify,
            durable: args.durable,
        }),
        check_space: !args.no_space_check,
    };
    let result = match (outcome, container) {
        // Zip with ranges: entry-parallel Mode A.
        (ProbeOutcome::Ranged { source, .. }, Container::Zip) => {
            let plan = plan_zip(&source, &cfg).await?;
            tracing::info!("{} entries", plan.entries.len());
            extract_zip(Arc::new(source), plan, opts).await
        }
        // 7z: one unit per folder; needs random access to read the header at the end.
        (ProbeOutcome::Ranged { source, .. }, Container::SevenZ) => {
            zs_stream::extract_sevenz(Arc::new(source), opts).await
        }
        (ProbeOutcome::NoRange { .. }, Container::SevenZ) => {
            return Err(Error::Unsupported(
                "7z archives need a server that supports range requests".into(),
            ))
        }
        // Zip without ranges (one stream), gzip, zstd and tar: Mode B.
        (
            outcome,
            Container::Zip | Container::Gzip | Container::Zstd | Container::Xz | Container::Tar,
        ) => {
            let name = zs_stream::single_file_name(&url, container);
            zs_stream::extract_stream(outcome, name, opts).await
        }
        (_, Container::Raw) => {
            return Err(Error::Unsupported(
                "this is not a supported archive; to just download it, use `zipstream get`".into(),
            ))
        }
        // RAR: one sequential stream through libarchive (feature `rar`).
        #[cfg(feature = "rar")]
        (outcome, Container::Rar4 | Container::Rar5) => {
            zs_stream::rar::extract_rar(outcome, opts).await
        }
        (_, other) => return Err(unsupported(other)),
    };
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

/// Default output name: the last non-empty path segment of the URL.
fn default_out_name(url: &reqwest::Url) -> String {
    url.path_segments()
        .and_then(|mut s| s.rfind(|p| !p.is_empty()))
        .filter(|n| *n != "." && *n != "..")
        .map_or_else(|| "download".to_string(), str::to_string)
}

pub async fn get(args: GetArgs, cancel: CancellationToken) -> Result<()> {
    let cfg = Config {
        connections: args.connections.fixed_or(8),
        block_size: args.block_size,
        ..Config::default()
    };
    cfg.validate()?;
    let url = parse_url(&args.url)?;
    let out = args
        .out
        .unwrap_or_else(|| std::path::PathBuf::from(default_out_name(&url)));
    let progress = CliProgress::new(std::io::stderr().is_terminal());
    let sink: Arc<dyn ProgressSink> = progress.clone();
    let opts = zs_raw::RawOptions {
        cfg: cfg.clone(),
        out,
        overwrite: args.overwrite,
        partial_suffix: args.partial_suffix,
        crc32: args.crc32,
        progress: sink.clone(),
        cancel: cancel.clone(),
    };
    tracing::info!("probing {}", scrub(url.as_str()));
    let result = match do_probe(&url, &cfg, args.no_proxy, &cancel).await? {
        ProbeOutcome::Ranged { source, .. } => {
            let total = source.identity().total_len;
            sink.on_event(zs_core::ProgressEvent::Planned {
                entries: 1,
                compressed: total,
                uncompressed: total,
            });
            zs_raw::download_raw(Arc::new(source), opts).await
        }
        ProbeOutcome::NoRange {
            total_len,
            first_chunk,
            rest,
            ..
        } => {
            sink.on_event(zs_core::ProgressEvent::Warning(
                "server ignores ranges: single connection, no resume".into(),
            ));
            if let Some(n) = total_len {
                sink.on_event(zs_core::ProgressEvent::Planned {
                    entries: 1,
                    compressed: n,
                    uncompressed: n,
                });
            }
            zs_raw::download_sequential(first_chunk, rest, total_len, opts).await
        }
    };
    progress.finish();
    let report = result?;
    println!(
        "downloaded {} bytes ({} blocks, {} resumed)",
        report.bytes, report.blocks, report.resumed_blocks
    );
    Ok(())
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
        let n = |s: &str| default_out_name(&reqwest::Url::parse(s).unwrap());
        assert_eq!(n("http://h/a/b/file.iso?x=1"), "file.iso");
        assert_eq!(n("http://h/a/b/"), "b");
        assert_eq!(n("http://h/"), "download");
    }

    #[test]
    fn urls_are_validated() {
        assert!(parse_url("https://x/y.zip").is_ok());
        assert!(parse_url("ftp://x/y.zip").is_err());
        assert!(parse_url("not a url").is_err());
    }

    #[test]
    fn unsupported_containers_say_why() {
        let e = unsupported(Container::Rar5).to_string();
        assert!(
            e.contains("built without RAR support") && e.contains("--features rar"),
            "{e}"
        );
        let e = unsupported(Container::Bzip2).to_string();
        assert!(
            e.contains("bzip2") && e.contains("not supported yet"),
            "{e}"
        );
    }
}
