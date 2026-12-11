//! Shared types, errors, config and the `RangeSource` trait for ZipStream.

mod config;
mod error;
mod password;
mod progress;
mod range;
mod sniff;
mod source;

pub use config::Config;
pub use error::{Error, Result};
pub use password::Password;
pub use progress::{NoProgress, ProgressEvent, ProgressSink};
pub use range::ByteRange;
pub use sniff::{sniff, Container};
pub use source::{ByteStream, RangeCtl, RangeSource, SourceIdentity};
