//! merge-core: the CRDT + op model.
//!
//! No I/O and no wall-clock: pure state and transitions, so `proptest` and
//! the simulator can drive it in isolation. (`clippy.toml` bans `std::time`
//! and the hash collections here, which is where nondeterminism would leak
//! in.)

mod crc;
mod op;
mod registers;
mod replica;
mod rga;
mod state;
mod tag;
pub mod wire;

pub use crc::{crc32c, crc32c_append};
pub use op::Op;
pub use registers::RegMap;
pub use replica::{Ack, Envelope, MintError, Offered, Replica, UnsafeWatermark};
pub use rga::Rga;
pub use state::{converge, Applied, DocState, LoadError, POISON_WINDOW};
pub use tag::{Lamport, ReplicaId, Tag};
