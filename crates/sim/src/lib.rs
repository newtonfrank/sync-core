//! sim: deterministic simulation of whole replicas under fault injection.
//!
//! [`run`] takes a 16-byte seed and plays out one schedule: several real
//! [`log_store::Store`]s editing one document over a faulty [`Network`] on
//! faulty [`SimDisk`]s, then healing, then being checked against each other
//! and against a reference (see [`properties`]). Everything random comes from
//! the seed and nothing else varies, so a failing seed is a complete bug
//! report.

pub mod faults;
pub mod network;
pub mod properties;
pub mod scheduler;
pub mod world;

pub use faults::{Bug, SimDisk};
pub use network::{Delivery, Faults, Network, NodeId, Occurrence};
pub use properties::Violation;
pub use scheduler::{Event, Sim, Step};
pub use world::{run, seed_at, Outcome, Profile, Stats, TraceEvent};
