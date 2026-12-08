//! Download only: save the file as it is, whatever it contains.

use std::path::PathBuf;
use std::sync::Arc;

use zs_core::{Error, ProgressEvent, ProgressSink, Result};
use zs_net::ProbeOutcome;
use zs_raw::{RawOptions, RawReport};

use crate::{Opened, Origin};

#[derive(Clone, Debug)]
pub struct DownloadRequest {
    /// The output file. See [`crate::default_out_name`].
    pub out: PathBuf,
    /// Replace an existing file and ignore an interrupted download.
    pub overwrite: bool,
    /// The finished file may replace an existing one; an interrupted download is continued.
    pub replace: bool,
    /// Write to `<out>.zsdl` and rename when finished.
    pub partial_suffix: bool,
    /// Expected CRC32 of the whole file.
    pub crc32: Option<u32>,
}

impl DownloadRequest {
    pub fn new(out: impl Into<PathBuf>) -> Self {
        Self {
            out: out.into(),
            overwrite: false,
            replace: false,
            partial_suffix: false,
            crc32: None,
        }
    }
}

impl Opened {
    /// Many connections and resume with ranges, otherwise one stream. Links only.
    pub async fn download(
        self,
        request: DownloadRequest,
        progress: Arc<dyn ProgressSink>,
    ) -> Result<RawReport> {
        let Origin::Link { outcome, .. } = self.origin else {
            return Err(Error::Unsupported(
                "this file is already on your computer".into(),
            ));
        };
        let opts = RawOptions {
            cfg: self.cfg,
            out: request.out,
            overwrite: request.overwrite,
            replace: request.replace,
            partial_suffix: request.partial_suffix,
            crc32: request.crc32,
            progress: progress.clone(),
            cancel: self.cancel,
        };
        let planned = |n: u64| ProgressEvent::Planned {
            entries: 1,
            compressed: n,
            uncompressed: n,
        };
        match outcome {
            ProbeOutcome::Ranged { source, .. } => {
                let total = zs_core::RangeSource::identity(&source).total_len;
                progress.on_event(planned(total));
                zs_raw::download_raw(Arc::new(source), opts).await
            }
            ProbeOutcome::NoRange {
                total_len,
                first_chunk,
                rest,
                ..
            } => {
                progress.on_event(ProgressEvent::Warning(
                    "server ignores ranges: single connection, no resume".into(),
                ));
                if let Some(n) = total_len {
                    progress.on_event(planned(n));
                }
                zs_raw::download_sequential(first_chunk, rest, total_len, opts).await
            }
        }
    }
}
