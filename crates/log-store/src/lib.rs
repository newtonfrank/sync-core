//! log-store: owned append-only log + snapshots.
//!
//! Native I/O only. Length-last CRC'd record segments, fsync-on-rotate
//! writer, torn-write-tolerant recovery scan, and snapshot/manifest
//! compaction. Stubbed in Milestone 0; implemented in Milestone 2.

pub mod reader;
pub mod segment;
pub mod snapshot;
pub mod writer;

pub use reader::{recover, replay, replay_from, Recovered};
pub use segment::{encode, try_decode, DecodeError, Record};
pub use snapshot::{load_newest_valid, persist, snapshot, Loaded, Manifest};
pub use writer::{Appended, BlockDev, FileDev, Writer};
