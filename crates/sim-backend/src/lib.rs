//! DME backend: accounts, sessions, profiles, inventory, stats, match history, friends,
//! leaderboards, sanctions and transactions in PostgreSQL.
//!
//! Nothing is written to the database during a match: the deterministic simulation and inputs
//! are processed in the game server's memory. When a match ends, the server sends the signed
//! result to the internal endpoint (`/internal/matches`); the backend verifies the signature
//! and writes everything in a single transaction.

pub mod api;
pub mod cli;
pub mod rules;
pub mod secret;
pub mod store;
