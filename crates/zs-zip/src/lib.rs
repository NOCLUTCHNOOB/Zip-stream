//! ZIP support: directory parsing, planning and (later) entry-parallel extraction.

pub mod bytes;
pub mod central;
pub mod eocd;
pub mod plan;

pub use plan::{build_plan, plan_zip, EntryKind, Method, ZipEntryPlan, ZipPlan};
