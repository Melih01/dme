//! Prediction/rollback sessions driven by server-confirmed inputs.
//!
//! Model:
//! - The **server** finalizes every player's input for each tick. If an input does not
//!   arrive in time, the player's last input is repeated instead. The finalized input set
//!   never changes and is broadcast to all clients.
//! - The **client** runs ahead of the server: it applies its own input immediately and
//!   repeats the last known input for the other players. If finalized inputs disagree with
//!   the prediction, it rewinds to the first mismatching tick and re-simulates.
//!
//! Because the simulation is deterministic, everyone applying the same finalized inputs
//! reaches the same state; only inputs travel over the network, never state. State digests
//! (checksums) compared at regular intervals catch the moment this assumption breaks.
//!
//! This crate knows nothing about networking or time; `sim-net` drives it.

mod client;
mod replay;
mod server;

pub use client::{ClientSession, ClientStats, Stalled};
pub use replay::{Replay, ReplayError};
pub use server::{ServerSession, Submit};
