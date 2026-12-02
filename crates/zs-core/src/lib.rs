//! Shared types, errors, config and the `RangeSource` trait for ZipStream.

mod config;
mod error;
mod progress;
mod range;
mod source;

pub use config::Config;
pub use error::{Error, Result};
pub use progress::{NoProgress, ProgressEvent, ProgressSink};
pub use range::ByteRange;
pub use source::{ByteStream, RangeSource, SourceIdentity};
