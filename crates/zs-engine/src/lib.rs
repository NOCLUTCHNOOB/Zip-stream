//! The one place that decides what a link or file is and how to handle it. Front ends (the `zipstream`
//! command line, and the app to come) only collect arguments and show progress.
//!
//! The flow is always: [`open`] a link or [`open_file`] an archive on this computer (see
//! [`parse_input`]), then do one thing with the [`Opened`] value:
//! - [`Opened::inspect`]: describe it,
//! - [`Opened::prepare_extract`], then [`ExtractJob::run`]: download and extract it,
//! - [`Opened::download`]: save the file as it is (links only).
//!
//! One `CancellationToken` passed to `open` stops everything that follows. For a folder of
//! archives see [`find_archives`].

mod batch;
mod download;
mod extract;
mod inspect;
mod local;
mod text;

use std::path::Path;
use std::sync::Arc;

use local::{open_local, LocalArchive};
use zs_core::RangeSource;
use zs_net::{probe_with, ClientOptions, ProbeOutcome};

pub use batch::{
    default_folder_name, extract_folder, find_archives, holds_other_files, FolderItem, FolderStep,
    FolderSummary,
};
pub use download::DownloadRequest;
pub use extract::{ExtractJob, ExtractRequest};
pub use inspect::{Inspection, ZipSummary};
pub use text::{container_name, default_out_name, parse_input, parse_url, scrub, Input};

pub use reqwest::Url;
pub use tokio_util::sync::CancellationToken;
pub use zs_core::{Config, Container, Error, Password, ProgressEvent, ProgressSink, Result};
pub use zs_net::{Fingerprint, LinkControl, LinkState};
pub use zs_raw::RawReport;
pub use zs_zip::ExtractReport;

/// Connections used by `Connections::Auto` where the count does not adapt.
pub const AUTO_CONNECTIONS: usize = 8;
/// Upper bound of `Connections::Auto` where the count does adapt (streamed archives).
pub const AUTO_MAX_CONNECTIONS: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Connections {
    #[default]
    Auto,
    Fixed(usize),
}

impl Connections {
    /// Connections for paths that do not adapt.
    pub fn fixed_or(self, auto: usize) -> usize {
        match self {
            Connections::Auto => auto,
            Connections::Fixed(n) => n,
        }
    }
}

/// What a user may tune. `Settings::default()` is what the command line uses without options.
#[derive(Clone, Debug)]
pub struct Settings {
    pub connections: Connections,
    pub block_size: u64,
    /// Memory used for blocks that are downloaded but not yet consumed.
    pub window_bytes: u64,
    /// Threads for block-parallel xz / seekable zstd decoding.
    pub decode_threads: Option<usize>,
    /// Ignore proxy environment variables.
    pub no_proxy: bool,
    /// Disk space beyond the extracted files that may be used to keep data for continuing
    /// zstd entries of a zip after a restart. Zero: they start again.
    pub extra_space: u64,
    /// Speed limit for downloads in bytes per second, for the whole process. Zero: none.
    pub max_rate: u64,
}

impl Default for Settings {
    fn default() -> Self {
        let cfg = Config::default();
        Self {
            connections: Connections::Auto,
            block_size: cfg.block_size,
            window_bytes: cfg.window_bytes,
            decode_threads: None,
            no_proxy: false,
            extra_space: cfg.extra_space,
            max_rate: cfg.max_rate,
        }
    }
}

impl Settings {
    /// Rejects unusable values. `open` does this too; call it to report them earlier.
    pub fn validate(&self) -> Result<()> {
        self.config().map(drop)
    }

    fn config(&self) -> Result<Config> {
        let mut cfg = Config {
            connections: self.connections.fixed_or(AUTO_CONNECTIONS),
            block_size: self.block_size,
            window_bytes: self.window_bytes,
            extra_space: self.extra_space,
            max_rate: self.max_rate,
            ..Config::default()
        };
        if let Some(t) = self.decode_threads {
            cfg.decode_threads = t;
        }
        cfg.validate()?;
        Ok(cfg)
    }
}

/// Process-wide setup. Call it once, before any other thread is started.
pub fn init() {
    // libarchive needs a UTF-8 locale for RAR names.
    #[cfg(feature = "rar")]
    zs_stream::rar::ensure_utf8_locale();
}

/// A link or file that has been looked at and not yet acted on.
pub struct Opened {
    cfg: Config,
    connections: Connections,
    origin: Origin,
    cancel: CancellationToken,
}

#[allow(clippy::large_enum_variant)] // one value per job, never stored in bulk
enum Origin {
    Link { url: Url, outcome: ProbeOutcome },
    File(LocalArchive),
}

/// Probes `url` (one small request): container type, size and whether the server supports
/// ranges.
pub async fn open(url: &Url, settings: &Settings, cancel: CancellationToken) -> Result<Opened> {
    let cfg = settings.config()?;
    tracing::info!("probing {}", scrub(url.as_str()));
    let client = ClientOptions {
        force_http1: false,
        no_proxy: settings.no_proxy,
    };
    let outcome = probe_with(url, &cfg, client, &cancel).await?;
    Ok(Opened {
        cfg,
        connections: settings.connections,
        origin: Origin::Link {
            url: url.clone(),
            outcome,
        },
        cancel,
    })
}

/// Looks at an archive on this computer. Its content decides the type, not its name.
pub fn open_file(path: &Path, settings: &Settings, cancel: CancellationToken) -> Result<Opened> {
    let cfg = settings.config()?;
    Ok(Opened {
        cfg,
        connections: settings.connections,
        origin: Origin::File(open_local(path, cancel.clone())?),
        cancel,
    })
}

impl Opened {
    /// The file name the server suggested for a link (`Content-Disposition`), cut down to its
    /// last component but otherwise as sent: make it safe before using it as a path.
    pub fn server_name(&self) -> Option<&str> {
        match &self.origin {
            Origin::Link {
                outcome: ProbeOutcome::Ranged { name, .. } | ProbeOutcome::NoRange { name, .. },
                ..
            } => name.as_deref(),
            Origin::File(_) => None,
        }
    }

    pub fn container(&self) -> Container {
        match &self.origin {
            Origin::Link {
                outcome:
                    ProbeOutcome::Ranged { container, .. } | ProbeOutcome::NoRange { container, .. },
                ..
            } => *container,
            Origin::File(a) => a.container,
        }
    }

    /// True for a file on this computer.
    pub fn is_local(&self) -> bool {
        matches!(self.origin, Origin::File(_))
    }

    /// Whether any part can be read on its own: a local file, or a server with range support
    /// (which also means parallel download and resume).
    pub fn ranged(&self) -> bool {
        !matches!(
            self.origin,
            Origin::Link {
                outcome: ProbeOutcome::NoRange { .. },
                ..
            }
        )
    }

    /// Pause, resume and link replacement for this run. `None` for local files and for
    /// servers without range support, which cannot carry on after a break.
    pub fn control(&self) -> Option<Arc<LinkControl>> {
        match &self.origin {
            Origin::Link {
                outcome: ProbeOutcome::Ranged { source, .. },
                ..
            } => Some(source.control()),
            _ => None,
        }
    }

    /// Continue resume data that was written for `then`, through this link, if it is the
    /// same file. Does nothing for local files and servers without ranges.
    pub async fn continue_from(&mut self, then: &Fingerprint) -> Result<()> {
        match &mut self.origin {
            Origin::Link {
                outcome: ProbeOutcome::Ranged { source, .. },
                ..
            } => source.continue_from(then).await,
            _ => Ok(()),
        }
    }

    /// Size of the file, if known.
    pub fn total_len(&self) -> Option<u64> {
        match &self.origin {
            Origin::Link { outcome, .. } => match outcome {
                ProbeOutcome::Ranged { source, .. } => {
                    Some(RangeSource::identity(source).total_len)
                }
                ProbeOutcome::NoRange { total_len, .. } => *total_len,
            },
            Origin::File(a) => Some(a.source.identity().total_len),
        }
    }
}
