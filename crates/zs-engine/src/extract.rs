//! Extraction: choosing the extractor for a link or a local file.

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use zs_core::{Config, Container, Error, Password, ProgressSink, RangeSource, Result};
use zs_net::ProbeOutcome;
use zs_sink::SinkOptions;
use zs_zip::{extract_zip, plan_zip, ExtractOptions, ExtractReport, JournalOptions, ZipPlan};

use crate::local;
use crate::text::container_name;
use crate::{Connections, Opened, Origin, ZipSummary, AUTO_MAX_CONNECTIONS};

/// Where to extract to and how to treat an earlier run.
#[derive(Clone, Debug)]
pub struct ExtractRequest {
    pub dest: PathBuf,
    /// Ignore an earlier interrupted run and overwrite its files.
    pub restart: bool,
    /// Replace files that are in the way, but keep what an interrupted run finished.
    pub overwrite: bool,
    /// Re-hash files from an earlier run before skipping them.
    pub verify: bool,
    /// Flush the resume journal after every entry.
    pub durable: bool,
    pub check_space: bool,
    /// For a protected zip. Never saved.
    pub password: Option<Password>,
}

impl ExtractRequest {
    /// The defaults: resume an interrupted run, check free space first.
    pub fn new(dest: impl Into<PathBuf>) -> Self {
        Self {
            dest: dest.into(),
            restart: false,
            overwrite: false,
            verify: false,
            durable: false,
            check_space: true,
            password: None,
        }
    }
}

#[allow(clippy::large_enum_variant)] // one value per job, never stored in bulk
enum Route {
    /// Zip with random access: entry-parallel.
    Zip(Arc<dyn RangeSource>, ZipPlan),
    /// 7z: needs random access to read the header at the end.
    SevenZ(Arc<dyn RangeSource>),
    /// Zip without ranges, gzip, xz, zstd and tar: one ordered stream.
    Stream {
        outcome: ProbeOutcome,
        /// Output name if it turns out to be a single compressed file.
        name: String,
        /// Version of a local file, for resume; servers send their own.
        version: Option<String>,
    },
    /// The stream, plus random access to the same bytes for a local file (a password-protected
    /// RAR needs it; the stream is for everything else).
    #[cfg(feature = "rar")]
    Rar(ProbeOutcome, Option<Arc<dyn RangeSource>>),
}

/// An archive that can be extracted, planned but with nothing written yet.
pub struct ExtractJob {
    cfg: Config,
    cancel: CancellationToken,
    /// The local archive, which must not be overwritten.
    local: Option<PathBuf>,
    route: Route,
}

fn unsupported(c: Container) -> Error {
    match c {
        // Reached only when the `rar` feature is off: with it, RAR is routed to its extractor.
        Container::Rar4 | Container::Rar5 => {
            Error::Unsupported("built without RAR support (rebuild with --features rar)".into())
        }
        Container::Raw => Error::Unsupported(
            "this is not a supported archive; to just download it, use `zipstream get`".into(),
        ),
        other => Error::Unsupported(format!(
            "{} archives are not supported yet (no plan yet)",
            container_name(other)
        )),
    }
}

/// Whether this build can extract such a container from a server with (`ranged`) or without
/// range support. An `Err` says why not; the file can still be downloaded as it is.
pub(crate) fn check_extractable(container: Container, ranged: bool) -> Result<()> {
    match container {
        Container::Zip | Container::Gzip | Container::Zstd | Container::Xz | Container::Tar => {
            Ok(())
        }
        Container::SevenZ if ranged => Ok(()),
        Container::SevenZ => Err(Error::Unsupported(
            "7z archives need a server that supports range requests".into(),
        )),
        Container::Rar4 | Container::Rar5 if cfg!(feature = "rar") => Ok(()),
        other => Err(unsupported(other)),
    }
}

impl Opened {
    /// See [`check_extractable`]. Needs no further request, so a front end can use it to
    /// offer "extract" or only "download".
    pub fn check_extractable(&self) -> Result<()> {
        check_extractable(self.container(), self.ranged())
    }

    /// Picks the extractor and, for a zip with random access, reads its directory.
    pub async fn prepare_extract(mut self) -> Result<ExtractJob> {
        let local = self.is_local();
        self.check_extractable().map_err(|e| {
            if local && self.container() == Container::Raw {
                Error::Unsupported("this is not a supported archive".into())
            } else {
                e
            }
        })?;
        let container = self.container();
        // Adaptive connections drive the streamed reader; ranged zip keeps a fixed count.
        let ranged_zip = self.ranged() && container == Container::Zip;
        if self.connections == Connections::Auto && !ranged_zip && !local {
            self.cfg.connections = AUTO_MAX_CONNECTIONS;
            self.cfg.adaptive_connections = true;
        }
        let Opened {
            cfg,
            origin,
            cancel,
            ..
        } = self;
        let (route, local) = match origin {
            Origin::Link {
                outcome: ProbeOutcome::Ranged { source, .. },
                ..
            } if matches!(container, Container::Zip | Container::SevenZ) => (
                random_access(Arc::new(source), container, &cfg).await?,
                None,
            ),
            #[cfg(feature = "rar")]
            Origin::Link { outcome, .. }
                if matches!(container, Container::Rar4 | Container::Rar5) =>
            {
                (Route::Rar(outcome, None), None)
            }
            Origin::Link { url, outcome } => {
                let route = Route::Stream {
                    name: zs_stream::single_file_name(&url, container),
                    outcome,
                    version: None,
                };
                (route, None)
            }
            Origin::File(a) => {
                let route = match container {
                    Container::Zip | Container::SevenZ => {
                        random_access(a.source, container, &cfg).await?
                    }
                    _ => {
                        let outcome = ProbeOutcome::NoRange {
                            name: None,
                            container,
                            total_len: Some(a.source.identity().total_len),
                            first_chunk: bytes::Bytes::new(),
                            rest: local::stream(&a.path)?,
                        };
                        match container {
                            #[cfg(feature = "rar")]
                            Container::Rar4 | Container::Rar5 => {
                                Route::Rar(outcome, Some(a.source.clone()))
                            }
                            _ => {
                                let file_name = a.path.file_name().unwrap_or_default();
                                Route::Stream {
                                    name: zs_stream::single_name(
                                        &file_name.to_string_lossy(),
                                        container,
                                    ),
                                    outcome,
                                    version: a.source.version(),
                                }
                            }
                        }
                    }
                };
                (route, Some(a.path))
            }
        };
        Ok(ExtractJob {
            cfg,
            cancel,
            local,
            route,
        })
    }
}

/// Zip or 7z over a source that can read any range.
async fn random_access(
    source: Arc<dyn RangeSource>,
    container: Container,
    cfg: &Config,
) -> Result<Route> {
    if container == Container::SevenZ {
        return Ok(Route::SevenZ(source));
    }
    let plan = plan_zip(&*source, cfg).await?;
    tracing::info!("{} entries", plan.entries.len());
    Ok(Route::Zip(source, plan))
}

impl ExtractJob {
    /// Entry count and sizes, when they are known before extracting (zip with random access).
    pub fn summary(&self) -> Option<ZipSummary> {
        match &self.route {
            Route::Zip(_, plan) => Some(ZipSummary::from(plan)),
            _ => None,
        }
    }

    pub async fn run(
        self,
        request: ExtractRequest,
        progress: Arc<dyn ProgressSink>,
    ) -> Result<ExtractReport> {
        let local = self.local.is_some();
        let opts = ExtractOptions {
            cfg: self.cfg,
            dest: request.dest,
            sink: SinkOptions {
                protect: self.local,
                ..SinkOptions::default()
            },
            progress,
            cancel: self.cancel,
            journal: Some(JournalOptions {
                restart: request.restart,
                overwrite: request.overwrite,
                verify: request.verify,
                durable: request.durable,
            }),
            check_space: request.check_space,
            password: request.password,
        };
        let result = match self.route {
            Route::Zip(source, plan) => extract_zip(source, plan, opts).await,
            Route::SevenZ(source) => zs_stream::extract_sevenz(source, opts).await,
            Route::Stream {
                outcome,
                name,
                version,
            } => zs_stream::extract_stream_versioned(outcome, name, version, opts).await,
            #[cfg(feature = "rar")]
            Route::Rar(outcome, seekable) => {
                zs_stream::rar::extract_rar_from(outcome, seekable, opts).await
            }
        };
        match result {
            // Nothing is remote here: say what actually happened.
            Err(Error::RemoteChanged) if local => Err(Error::Unsupported(
                "the destination holds an unfinished extraction of a different or since-changed \
                 archive; choose another folder or restart"
                    .into(),
            )),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn what_can_be_extracted() {
        for c in [
            Container::Zip,
            Container::Gzip,
            Container::Zstd,
            Container::Xz,
            Container::Tar,
        ] {
            assert!(check_extractable(c, true).is_ok() && check_extractable(c, false).is_ok());
        }
        assert!(check_extractable(Container::SevenZ, true).is_ok());
        let e = check_extractable(Container::SevenZ, false).unwrap_err();
        assert!(e.to_string().contains("range requests"), "{e}");
        let e = check_extractable(Container::Raw, true).unwrap_err();
        assert!(e.to_string().contains("zipstream get"), "{e}");
        assert!(check_extractable(Container::Bzip2, true).is_err());
        assert_eq!(
            check_extractable(Container::Rar5, true).is_ok(),
            cfg!(feature = "rar")
        );
    }
}
