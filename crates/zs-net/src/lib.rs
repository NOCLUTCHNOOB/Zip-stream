//! HTTP layer: validated range requests, retry with backoff, client construction.

pub mod client;
pub mod control;
pub mod header;
pub mod probe;
pub mod rate;
pub mod retry;
pub mod source;

pub use client::{build_client, build_client_with, ClientOptions};
pub use control::{Fingerprint, LinkControl, LinkState};
pub use header::{
    content_disposition_name, parse_content_range, range_header, suffix_header, ContentRange,
};
pub use probe::{probe, probe_with, ProbeOutcome, PROBE_BYTES};
pub use retry::{retry, retry_with, RetryPolicy};
pub use source::HttpSource;
