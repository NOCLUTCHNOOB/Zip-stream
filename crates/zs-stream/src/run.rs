//! `extract_stream`: probe outcome in, files out, one pass, one blocking thread.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use zs_core::{Container, Error, ProgressEvent, Result, SourceIdentity};
use zs_net::ProbeOutcome;
use zs_sink::{
    check_header, DestRoot, Journal, JournalHeader, LimitTracker, OpenMode, JOURNAL_DIR,
};
use zs_zip::decode::io_to_error;
use zs_zip::{ExtractOptions, ExtractReport};

use crate::decode::{detect_inner, make_decoder, Inner};
use crate::meter::Meter;
use crate::single::extract_single;
use crate::source::{open_stream, SourceError, Taps};
use crate::tar_extract::{drain, extract_tar, DoneMap, TarCtx};
use crate::zip_stream::extract_zip_stream;

fn container_name(c: Container) -> String {
    format!("{c:?}").to_lowercase()
}

fn stream_header(c: Container, id: &SourceIdentity) -> JournalHeader {
    JournalHeader {
        v: 1,
        container: container_name(c),
        total_len: id.total_len,
        etag: id.etag.clone(),
        last_modified: id.last_modified.clone(),
        entries: 0,
        plan_crc: 0,
    }
}

/// Extracts a gzip, zstd or tar object. `name_hint` names the output when the object turns
/// out to be a single compressed file (see `single_file_name`).
///
/// Resume (when `opts.journal` is set) re-reads and re-decodes everything from the start and
/// only skips *writing* entries the journal lists as finished: it cannot avoid downloading
/// the bytes again.
pub async fn extract_stream(
    outcome: ProbeOutcome,
    name_hint: String,
    opts: ExtractOptions,
) -> Result<ExtractReport> {
    extract_stream_versioned(outcome, name_hint, None, opts).await
}

/// [`extract_stream`] for a source whose version the caller knows (a local file's size and
/// time). A resume is refused when `version` differs from the earlier run's, as for an ETag.
pub async fn extract_stream_versioned(
    outcome: ProbeOutcome,
    name_hint: String,
    version: Option<String>,
    opts: ExtractOptions,
) -> Result<ExtractReport> {
    opts.cfg.validate()?;
    let container = match &outcome {
        ProbeOutcome::Ranged { container, .. } | ProbeOutcome::NoRange { container, .. } => {
            *container
        }
    };
    let zip_over_stream =
        container == Container::Zip && matches!(outcome, ProbeOutcome::NoRange { .. });
    if !zip_over_stream
        && !matches!(
            container,
            Container::Gzip | Container::Zstd | Container::Xz | Container::Tar
        )
    {
        return Err(Error::Unsupported(format!(
            "{container:?} is not a stream container"
        )));
    }
    let compressed = Arc::new(AtomicU64::new(0));
    let source_err: SourceError = Arc::default();
    let taps = Taps {
        compressed: compressed.clone(),
        err: source_err.clone(),
        progress: Some(opts.progress.clone()),
    };
    let opened = open_stream(outcome, &opts.cfg, &opts.cancel, taps).await;
    for note in &opened.notes {
        opts.progress.on_event(ProgressEvent::Warning(note.clone()));
    }
    let mut header = stream_header(container, &opened.identity);
    if version.is_some() {
        header.etag = version;
    }
    opts.progress.on_event(ProgressEvent::Planned {
        entries: 0,
        compressed: opened.identity.total_len,
        uncompressed: 0,
    });

    // Resume state (the journal is created before anything is written).
    let jdir = opts.dest.join(JOURNAL_DIR);
    // A zip read from a plain stream has no resume (see `zip_stream`).
    let journal_opts = if zip_over_stream {
        None
    } else {
        opts.journal.clone()
    };
    let mut done = DoneMap::new();
    let mut owned = std::collections::HashSet::new();
    let mut restarting = false;
    let mut had_journal = false;
    if let Some(jo) = &journal_opts {
        if jo.restart {
            Journal::discard(&jdir)?;
            restarting = true;
        } else if let Some((old, entries, created)) = Journal::load(&jdir)? {
            check_header(&old, &header)?;
            owned = created;
            had_journal = true;
            done = entries
                .into_iter()
                .map(|e| ((e.i, e.name), (e.size, e.crc)))
                .collect::<HashMap<_, _>>();
        }
    }
    let journal: Option<Arc<Journal>> = match &journal_opts {
        None => None,
        Some(jo) if had_journal => Some(Arc::new(Journal::open_append(&jdir, jo.durable)?)),
        Some(jo) => Some(Arc::new(Journal::create(&jdir, &header, jo.durable)?)),
    };
    let mode = if restarting || journal_opts.as_ref().is_some_and(|j| j.overwrite) {
        OpenMode::Truncate
    } else if had_journal {
        OpenMode::Resume
    } else {
        OpenMode::CreateNew
    };
    let verify = journal_opts.as_ref().is_some_and(|j| j.verify);

    let reader = opened.reader;
    let decoded_already = opened.decoded;
    let job_journal = journal.clone();
    let job_err = source_err.clone();
    let job = tokio::task::spawn_blocking(move || -> Result<ExtractReport> {
        let root =
            DestRoot::new(&opts.dest, opts.sink.clone())?.tracking(job_journal.as_ref(), owned);
        let mut meter = Meter::new(
            &opts.cfg,
            compressed,
            opts.cancel.clone(),
            opts.dest.clone(),
            opts.check_space,
        );
        if zip_over_stream {
            let limits = LimitTracker::new(&opts.cfg);
            let z = extract_zip_stream(
                reader,
                &root,
                &mut meter,
                &limits,
                opts.progress.as_ref(),
                mode,
            )?;
            return Ok(ExtractReport {
                files: z.files,
                dirs: z.dirs,
                bytes_written: z.bytes_written,
                ..ExtractReport::default()
            });
        }
        let decoded = if decoded_already {
            reader
        } else {
            make_decoder(container, reader)?
        };
        let (inner, decoded) = detect_inner(decoded).map_err(io_to_error)?;
        let mut report = ExtractReport::default();
        match inner {
            Inner::Tar => {
                let limits = LimitTracker::new(&opts.cfg);
                let mut ctx = TarCtx {
                    root: &root,
                    meter: &mut meter,
                    limits: &limits,
                    progress: opts.progress.as_ref(),
                    mode,
                    journal: job_journal.as_deref(),
                    done: &done,
                    verify,
                };
                let (t, rest) = extract_tar(decoded, &mut ctx)?;
                // Read the stream to its end: that is what checks a gzip trailer.
                drain(rest, &mut meter)?;
                report.files = t.files;
                report.dirs = t.dirs;
                report.skipped = t.skipped;
                report.bytes_written = t.bytes_written;
                report.resumed_files = t.resumed_files;
                report.resumed_bytes = t.resumed_bytes;
            }
            Inner::Single => {
                let n = extract_single(
                    decoded,
                    &name_hint,
                    &root,
                    &mut meter,
                    opts.progress.as_ref(),
                    mode,
                )?;
                report.files = 1;
                report.bytes_written = n;
            }
        }
        Ok(report)
    });
    let result = match job.await {
        Ok(r) => r,
        Err(e) => Err(Error::Io(std::io::Error::other(format!(
            "extraction task failed: {e}"
        )))),
    };
    // A failure of the source wins over what the decoder made of it.
    let result = match result {
        Err(e) => {
            let source = job_err.lock().ok().and_then(|mut s| s.take());
            Err(source.unwrap_or(e))
        }
        ok => ok,
    };
    match result {
        Ok(mut report) => {
            if let Some(c) = &opened.counting {
                report.requests = c.requests();
            }
            if let Some(j) = journal {
                match Arc::try_unwrap(j) {
                    Ok(j) => j.finish()?,
                    Err(_) => Journal::discard(&jdir)?,
                }
            }
            Ok(report)
        }
        Err(e) => {
            if let Some(j) = &journal {
                let _ = j.flush();
            }
            Err(e)
        }
    }
}
