//! Networking layer: wire protocol, transport abstraction, and server/client drivers.
//!
//! The drivers never read the clock themselves; the caller passes the current time in
//! milliseconds on every `update` call. This lets the same code run both over real UDP
//! and in the deterministic network simulator used by the tests.
//!
//! This layer currently has **no encryption or authentication**; the UDP transport is
//! for development only. In production, `Transport` is meant to be replaced with an
//! encrypted transport (e.g. QUIC).

pub mod auth;
pub mod bits;
pub mod client;
#[cfg(any(not(target_family = "wasm"), target_os = "emscripten"))]
pub mod host;
pub mod limit;
#[cfg(any(not(target_family = "wasm"), target_os = "emscripten"))]
pub mod metrics;
pub mod proto;
pub mod server;
pub mod transport;

pub use auth::{ticket_from_hex, ticket_to_hex, Auth, JoinTicket, MatchResult, TicketBytes, TICKET_LEN};
pub use client::{ClientConfig, ClientState, InputDelay, NetClient, NetStats};
pub use server::{DesyncReport, NetLimits, NetServer, ServerConfig};
pub use transport::{LinkConditions, MemEndpoint, MemoryNet, Transport, UdpTransport};
