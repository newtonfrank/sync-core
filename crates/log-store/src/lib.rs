//! log-store: an owned append-only log with snapshots.
//!
//! [`Store`] is the way in: a [`merge_core::Replica`] made durable. Below it
//! are the pieces it is built from — the record format ([`segment`]), the
//! length-last [`writer`], the recovery scan ([`reader`]), snapshots with
//! fallback ([`snapshot`]) — and [`dir`], the seam where the simulator swaps
//! the filesystem for one that loses power.

pub mod dir;
pub mod reader;
pub mod segment;
pub mod snapshot;
pub mod store;
pub mod writer;

pub use dir::{Dir, FsDir};
pub use reader::{scan, Corruption};
pub use segment::{encode, try_decode, DecodeError};
pub use snapshot::Manifest;
pub use store::{EditError, OpenError, Store};
pub use writer::{BlockDev, FileDev, Writer};
