//! The one place that decides what a link is and how to handle it. Front ends (the `zipstream`
//! command line, and the app to come) only collect arguments and show progress.
//!
//! The flow is always: [`open`] a link, then do one thing with the [`Opened`] value:
//! - [`Opened::inspect`]: describe it,
//! - [`Opened::prepare_extract`], then [`ExtractJob::run`]: download and extract it,
//! - [`Opened::download`]: save the file as it is.
//!
//! One `CancellationToken` passed to `open` stops everything that follows.

mod download;
mod extract;
mod inspect;
mod text;

use zs_net::{probe_with, ClientOptions, ProbeOutcome};

pub use download::DownloadRequest;
pub use extract::{ExtractJob, ExtractRequest};
pub use inspect::{Inspection, ZipSummary};
pub use text::{container_name, default_out_name, parse_url, scrub};

pub use reqwest::Url;
pub use tokio_util::sync::CancellationToken;
pub use zs_core::{Config, Container, Error, ProgressEvent, ProgressSink, Result};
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

/// A link that has been looked at (one small request) and not yet acted on.
pub struct Opened {
    url: Url,
    cfg: Config,
    connections: Connections,
    outcome: ProbeOutcome,
    cancel: CancellationToken,
}

/// Probes `url`: container type, size and whether the server supports ranges.
pub async fn open(url: &Url, settings: &Settings, cancel: CancellationToken) -> Result<Opened> {
    let cfg = settings.config()?;
    tracing::info!("probing {}", scrub(url.as_str()));
    let client = ClientOptions {
        force_http1: false,
        no_proxy: settings.no_proxy,
    };
    let outcome = probe_with(url, &cfg, client, &cancel).await?;
    Ok(Opened {
        url: url.clone(),
        cfg,
        connections: settings.connections,
        outcome,
        cancel,
    })
}

impl Opened {
    pub fn container(&self) -> Container {
        match &self.outcome {
            ProbeOutcome::Ranged { container, .. } | ProbeOutcome::NoRange { container, .. } => {
                *container
            }
        }
    }

    /// Whether the server supports range requests (parallel download and resume).
    pub fn ranged(&self) -> bool {
        matches!(self.outcome, ProbeOutcome::Ranged { .. })
    }

    /// Size of the file, if the server said.
    pub fn total_len(&self) -> Option<u64> {
        match &self.outcome {
            ProbeOutcome::Ranged { source, .. } => {
                Some(zs_core::RangeSource::identity(source).total_len)
            }
            ProbeOutcome::NoRange { total_len, .. } => *total_len,
        }
    }
}
