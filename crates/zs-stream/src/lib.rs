//! Mode B: streaming extraction of gzip, zstd and tar archives in one pass.
//!
//! The compressed bytes arrive through one `Read` (parallel ordered blocks when the server
//! supports ranges, a single connection when it does not), pass through a decoder and go
//! straight to their final files. Nothing but the output is ever written.

pub mod decode;
pub mod earlier;
pub mod meter;
pub mod parallel;
#[cfg(feature = "rar")]
pub mod rar;
#[cfg(feature = "rar")]
pub mod rar_crypt;
#[cfg(feature = "rar")]
pub mod rar_scan;
pub mod run;
pub mod sevenz;
pub mod single;
pub mod source;
pub mod tar_extract;
pub mod xz;
pub mod zip_stream;
pub mod zstd_seekable;

#[cfg(feature = "rar")]
pub use rar::{extract_rar, extract_rar_from};
pub use run::{extract_stream, extract_stream_versioned};
pub use sevenz::extract_sevenz;
pub use single::{single_file_name, single_name};
