//! Ordered parallel range reading with a bounded reorder window.
//!
//! `OrderedRangeReader` fetches blocks of a byte range in parallel, keeps at most
//! `window_blocks` of them claimed at once (the memory bound and the backpressure), and
//! hands them to the consumer in strict order.

pub mod adapters;
pub mod controller;
pub mod driver;
pub mod gate;
pub mod ordered_map;
pub mod steal;
pub mod window;

pub use adapters::BlockingReader;
pub use driver::{OrderedRangeReader, ReaderParams, ReaderStats, StatsHandle};
pub use gate::ConnectionGate;
pub use ordered_map::OrderedMap;
