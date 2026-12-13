//! Describing a link without downloading it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use zs_core::{ByteRange, ByteStream, Container, RangeSource, Result, SourceIdentity};
use zs_net::ProbeOutcome;
use zs_zip::{plan_zip, ZipPlan};

use crate::{Opened, Origin};

/// What a zip's directory says is inside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZipSummary {
    pub entries: u64,
    pub compressed: u64,
    pub uncompressed: u64,
    /// Some files need a password to extract.
    pub encrypted: bool,
}

impl From<&ZipPlan> for ZipSummary {
    fn from(p: &ZipPlan) -> Self {
        Self {
            entries: p.entries.len() as u64,
            compressed: p.total_compressed,
            uncompressed: p.total_uncompressed,
            encrypted: p.is_encrypted(),
        }
    }
}

#[derive(Debug)]
pub struct Inspection {
    pub container: Container,
    pub total_len: Option<u64>,
    pub ranged: bool,
    /// A file on this computer.
    pub local: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Only for a local zip or one on a server with ranges. An `Err` means it was reached but the
    /// directory could not be used (encrypted, damaged, ...); the fields above still hold.
    pub zip: Option<Result<ZipSummary>>,
    /// A 7z archive whose header or data needs a password (only checked for a local 7z or one
    /// on a server with ranges).
    pub sevenz_encrypted: bool,
    /// A RAR archive that starts with encrypted headers or an encrypted file (read from the
    /// first bytes, so a file that is protected only further in is not noticed).
    pub rar_encrypted: bool,
    /// HTTP requests made, including the probe (0 for a local file).
    pub requests: u64,
}

/// Counts range requests.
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

impl Opened {
    /// Size, type and, for a zip, what is inside. Reads at most the zip directory.
    pub async fn inspect(self) -> Inspection {
        let container = self.container();
        let local = self.is_local();
        let mut out = Inspection {
            container,
            total_len: self.total_len(),
            ranged: self.ranged(),
            local,
            etag: None,
            last_modified: None,
            zip: None,
            sevenz_encrypted: false,
            rar_encrypted: false,
            requests: u64::from(!local),
        };
        let source: Arc<dyn RangeSource> = match self.origin {
            Origin::Link {
                outcome: ProbeOutcome::Ranged { source, .. },
                ..
            } => {
                let id = source.identity().clone();
                out.etag = id.etag;
                out.last_modified = id.last_modified;
                Arc::new(source)
            }
            Origin::File(a) => a.source,
            #[cfg_attr(not(feature = "rar"), allow(unused_variables))]
            Origin::Link {
                outcome: ProbeOutcome::NoRange { first_chunk, .. },
                ..
            } => {
                #[cfg(feature = "rar")]
                if matches!(container, Container::Rar4 | Container::Rar5) {
                    out.rar_encrypted =
                        zs_stream::rar_scan::head_encrypted(&first_chunk) == Some(true);
                }
                return out;
            }
        };
        if container == Container::Zip {
            let counting = Counting {
                inner: source,
                n: AtomicU64::new(0),
            };
            let plan = plan_zip(&counting, &self.cfg).await;
            if !local {
                out.requests += counting.n.load(Ordering::SeqCst);
            }
            out.zip = Some(plan.map(|p| ZipSummary::from(&p)));
        } else if container == Container::SevenZ {
            let counting = Arc::new(Counting {
                inner: source,
                n: AtomicU64::new(0),
            });
            out.sevenz_encrypted =
                zs_stream::sevenz::needs_password(counting.clone(), &self.cfg).await;
            if !local {
                out.requests += counting.n.load(Ordering::SeqCst);
            }
        } else if matches!(container, Container::Rar4 | Container::Rar5) {
            #[cfg(feature = "rar")]
            {
                let counting = Counting {
                    inner: source,
                    n: AtomicU64::new(0),
                };
                out.rar_encrypted = zs_stream::rar_crypt::encrypted(&counting).await;
                if !local {
                    out.requests += counting.n.load(Ordering::SeqCst);
                }
            }
        }
        out
    }
}
