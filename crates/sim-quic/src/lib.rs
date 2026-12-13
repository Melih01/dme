//! Encrypted transport: unreliable datagrams over QUIC (quinn).
//!
//! Implements the `sim_net::Transport` interface; drivers use it the same way as plain UDP.
//! What QUIC provides:
//!
//! - **Encryption and integrity** (TLS 1.3): packets cannot be read or modified in transit.
//! - **Server identity:** the client talks only to a server holding the certificate it was given in advance.
//! - **Connection migration:** the connection survives a change of client address (Wi-Fi → cellular).
//!   Since the server side uses a connection ID instead of an address, the game protocol
//!   never sees the address change.
//!
//! Development setup: the server generates a self-signed certificate at startup and the
//! client pins it. In production the certificate (or its fingerprint) is distributed over
//! a secure channel via the matchmaking service.
//!
//! The browser has no UDP sockets, so on Emscripten (Godot web exports) the same types exist but
//! never connect (`web.rs`): a web build compiles unchanged and can run offline simulations.

#[cfg(not(target_os = "emscripten"))]
mod native;
#[cfg(not(target_os = "emscripten"))]
pub use native::*;

#[cfg(target_os = "emscripten")]
mod web;
#[cfg(target_os = "emscripten")]
pub use web::*;
