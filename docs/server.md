# Dedicated server, bots and load tests

`sim-server` turns any `Game` into ready-made binaries. Each is one line in your project:

```rust
// src/bin/mygame-server.rs
fn main() -> std::io::Result<()> { sim_server::host::main::<mygame::MyGame>() }
// src/bin/mygame-bot.rs
fn main() -> std::io::Result<()> { sim_server::bot::main::<mygame::MyGame>(mygame::bot_input) }
// src/bin/mygame-loadtest.rs
fn main() -> std::io::Result<()> { sim_server::loadtest::main::<mygame::MyGame>(mygame::bot_input) }
```

`bot_input` is a `fn(seed: u32, slot: u32, tick: u32) -> Input` that scripts a bot.

## Modes

**Single match** (development):

```sh
mygame-server --port 7777 --players 2                     # plain UDP, unencrypted
mygame-server --port 7777 --players 2 --quic --identity srv  # QUIC; writes srv.cert.der / srv.key.der
mygame-bot --connect 127.0.0.1:7777 --quic --cert srv.cert.der
```

**Lobby** (production): matchmaking + match servers in one process, all over QUIC.

```sh
mygame-server --lobby --identity srv --port 7777 --players 4 --min-players 2 --fill-wait 8 \
  --match-ports 7800-7899 --max-seconds 600 \
  --status-port 8090 --metrics-log metrics.jsonl --results-dir results \
  --accounts-url http://127.0.0.1:8082 --results-url "http://127.0.0.1:8082/internal/matches?server=main"
mygame-bot --lobby 127.0.0.1:7777 --cert srv.cert.der --id 1
```

| Flag | Meaning |
|---|---|
| `--identity prefix` | Persistent TLS identity `prefix.cert.der` (public, ship it to clients) and `prefix.key.der` (secret). Created on first run. |
| `--players`, `--min-players`, `--fill-wait` | Match size; start early with `--min-players` after `--fill-wait` seconds. |
| `--match-ports a-b` | UDP range for matches; open it (and the lobby port) in the firewall. |
| `--public-ip` | Address announced for matches; omit to reuse the address the client used for the lobby. |
| `--max-seconds` | Match time limit; the result comes from `Game::outcome(world, true)`. |
| `--start-timeout` | A match closes if not every player has connected within this many seconds (default 60). |
| `--status-port` | `GET /status` returns the latest metrics sample as JSON. Keep it firewalled. |
| `--metrics-log` | One JSON line every 5 s (tick P99, CPU, RAM, network). |
| `--results-dir` | Replay and signed result of every match. |
| `--accounts-url`, `--results-url` | Use `dme-api` for accounts, friends, bans and match results. Without them a local accounts file is used. |
| `--dev-identity` | Accept `dev:<n>` identities. Tests only, never in production. |

Clients must trust the server certificate: embed `srv.cert.der` in the game and pass it to
`connect_lobby` / `connect_quic`. Keep the identity across redeploys or every client breaks.

## Lobby and matches on different machines

With `--cluster-listen` the lobby only does matchmaking and hands each match to a **match host**
on another machine. Matches no longer stop when the lobby restarts, and capacity grows by starting
more hosts. Without the flag everything runs in one process as before.

```sh
# lobby machine (next to dme-api and PostgreSQL)
mygame-server --lobby --identity srv --port 7777 --players 4 --max-seconds 600 \
  --cluster-listen 0.0.0.0:7795 --status-port 8090 --results-dir results \
  --accounts-url http://127.0.0.1:8082 --results-url "http://127.0.0.1:8082/internal/matches?server=main"
# each match machine: a copy of srv.cert.der and srv.key.der from the lobby
mygame-server --match-host --identity srv --lobby-control <lobby ip>:7795 \
  --match-ports 8000-8099 --public-ip <this machine's ip> --name m1 \
  --drain-file /var/lib/mygame/drain --status-port 8092
```

| Flag | Meaning |
|---|---|
| `--cluster-listen addr` | Lobby: TCP port match hosts register on. Allow it only from the match hosts' addresses. |
| `--local-fallback` | Lobby: open matches in its own process when no host has room (useful while migrating). |
| `--match-host` | Run matches for a remote lobby. Needs the lobby's identity files. |
| `--lobby-control host:port` | The lobby's `--cluster-listen` address; the host reconnects on its own. |
| `--public-ip`, `--name`, `--capacity` | Address announced to players (default: as the lobby sees the host), label, most matches at once (default: size of the port range). |
| `--drain-file path` | While the file exists the host takes no new matches (`touch` to drain, `rm` to resume). |
| `--exit-when-drained` | Exit once draining and empty (for updates without dropping matches). |

How it works: the host connects to the lobby and proves it holds the server identity (a key derived
from `srv.key.der` authenticates every control frame), reports its load every 2 s, and opens the
matches the lobby sends to the least loaded host. Players get tickets for that host, which verifies
them itself. Finished results and replays travel back to the lobby, which stores and forwards them
as before, also for matches that ended while the lobby was down. The lobby's status page lists the
hosts under `hosts` (name, address, running/capacity, CPU, draining, last heartbeat). A host that
goes silent for 10 s is dropped and its players are released. See `sim_platform::cluster`.

## Load testing

```sh
# from another machine; the status port is reached through an SSH tunnel (ssh -L 8090:127.0.0.1:8090 host)
mygame-loadtest --cert srv.cert.der --lobby host:7777 --status http://127.0.0.1:8090/status --profile basic
```

Profiles: basic (50 bots / 15 min), normal, load, stress, capacity, soak; or `--bots N --seconds S`.
It checks tick P99, packet loss, desyncs, CPU and RAM against the targets in `sim_server::loadtest`
and exits 0 only if all hold.

## Join tickets

Outside lobby mode, `--auth-key key.hex --match-id N` makes the server accept only players with a
ticket signed by that key (`sim_net::JoinTicket::sign`). The `dme_join_ticket` MCP tool mints one.
