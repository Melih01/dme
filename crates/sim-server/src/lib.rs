//! Game-agnostic server and bot entry points. A game's binaries are a few lines that call these
//! with its own `Game` type, e.g. `fn main() { sim_server::host::main::<MyGame>() }`.

pub mod bot;
pub mod host;
pub mod loadtest;
pub mod results;
pub mod status;
