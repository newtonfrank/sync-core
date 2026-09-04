//! sim: deterministic simulation harness.
//!
//! Single-threaded virtual-time scheduler with a seeded PRNG, injectable
//! network faults (partition/reorder/dup/drop), and process-kill/disk-full
//! injectors, asserting byte-identical convergence and crash recovery.
//! Stubbed in Milestone 0; implemented in Milestone 3. The `make sim` /
//! `make replay` entrypoint (`src/main.rs`) is added alongside it.

pub mod network;
pub mod scheduler;

pub use network::{Delivery, Faults, Network, NodeId};
pub use scheduler::{Event, Sim, Step};
