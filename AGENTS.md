# DME engine: agent guide

This repository is the DME library itself (deterministic, server-authoritative rollback
netcode in Rust). Games live in their own repositories; create one with the `dme_new_game`
MCP tool or `cargo run -p dme-mcp -- new <dir> <name>`.

## Layout

| Path | What |
|---|---|
| `crates/sim-math`, `sim-frame`, `sim-physics`, `sim-core` | Deterministic simulation core |
| `crates/sim-rollback`, `sim-net`, `sim-quic` | Rollback sessions, protocol, transports |
| `crates/sim-platform`, `sim-server`, `sim-backend` | Lobby/social, server entry points, PostgreSQL backend |
| `crates/sim-godot` | Godot 4 bridge (not a default member) |
| `crates/sim-testkit` | Test-only game fixture (not published) |
| `crates/dme-mcp` | MCP server for agents + game project templates (`templates/game/*.tmpl`) |
| `docs/` | Guides; also served by the `dme_guide` MCP tool |

## Commands

```sh
cargo test --release                                      # all tests (golden hashes included)
cargo clippy --all-targets -- -D clippy::disallowed_methods
cargo test --release -p sim-godot                         # Godot bridge
DATABASE_URL=postgres://... cargo test --release -p sim-backend --test postgres
```

## Rules

- Everything (code, comments, docs, messages) is in English.
- Determinism: no `std` float transcendental functions in simulation code (use
  `sim_math::scalar`), components are `Pod`, no `HashMap` iteration, clocks, OS randomness or I/O
  in the simulation. Bump `sim_core::SIM_VERSION` and regenerate golden hashes when a change
  alters simulation results; never "fix" a failing golden test by just updating the constant
  without understanding why it changed.
- Wire formats, JSON keys, CLI flags and SQL migrations are public contracts; change them only
  deliberately (new migrations, never edit applied ones).
- When changing templates in `crates/dme-mcp/templates/game`, scaffold a project and run its
  `cargo test --release` to verify.
