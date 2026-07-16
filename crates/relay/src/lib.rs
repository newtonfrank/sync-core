//! relay: dumb tokio fan-out server.
//!
//! No merge logic lives here by architectural rule — it only relays
//! opaque ops between peers over WebSocket. Stubbed in Milestone 0;
//! implemented in Milestone 5 (`src/main.rs` added as the binary entrypoint).
