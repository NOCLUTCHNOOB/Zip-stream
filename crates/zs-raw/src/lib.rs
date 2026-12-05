//! Mode C: download a raw file with N connections, each writing straight to its final offset.
//!
//! No `.part` file and no merge step. A pre-allocated file looks complete after a crash, so a
//! small sidecar (`<out>.zsj`) marks it unfinished until the last block has landed.

pub mod bitmap;
pub mod download;
pub mod positional;
pub mod sidecar;

pub use download::{download_raw, download_sequential, RawOptions, RawReport};
