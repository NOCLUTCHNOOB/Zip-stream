//! Dev-only test kit: a Range-capable HTTP test server with fault injection,
//! deterministic fixture builders and an in-memory `RangeSource`.

pub mod fixtures;
pub mod mem_source;
pub mod range_parse;
pub mod rar;
pub mod server;
pub mod sevenz;
pub mod synthetic;

pub use mem_source::MemSource;
pub use range_parse::{parse_range_header, RangeParse};
pub use server::{Behavior, RequestRecord, TestServer};
