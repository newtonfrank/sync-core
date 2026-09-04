//! merge-core: the CRDT + op model.
//!
//! `no_std`-friendly, no I/O, no wall-clock. Pure state + transitions so
//! `proptest` can hammer it in isolation. Stubbed in Milestone 0; the
//! RGA sequence, LWW register map, tags, and op model land in Milestone 1.

mod op;
mod registers;
mod rga;
mod state;
mod tag;

pub use op::Op;
pub use registers::RegMap;
pub use rga::Rga;
pub use state::{converge, Applied, DocState, LoadError};
pub use tag::{Lamport, ReplicaId, Tag};
