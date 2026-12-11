//! ZIP support: directory parsing, planning and entry-parallel extraction.

pub mod bytes;
pub mod central;
mod continuing;
pub mod crypt;
pub mod decode;
pub mod eocd;
pub mod extract;
pub mod local;
pub mod plan;
pub mod resume;
pub mod units;

pub use decode::run_entry;
pub use extract::{extract_zip, CountingSource, ExtractOptions, ExtractReport, JournalOptions};
pub use local::read_local_header;
pub use plan::{build_plan, plan_zip, EntryKind, Method, ZipEntryPlan, ZipPlan};
