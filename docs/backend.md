# Backend (`dme-api`)

Optional PostgreSQL service for persistent player data: accounts, sessions, guest accounts,
profiles, friends, inventory, match history, leaderboards (Elo), sanctions and transactions.
Nothing touches the database during a match; the game server posts a signed result when a
match ends and the backend verifies and stores it in one transaction.

Ship it as a one-line binary in your project:

```rust
// src/bin/dme-api.rs
fn main() -> Result<(), Box<dyn std::error::Error>> { sim_backend::cli::main() }
```

## Running

```sh
export DATABASE_URL=postgres://mygame@localhost/mygame?host=/var/run/postgresql
dme-api serve --listen 127.0.0.1:8081 --internal 127.0.0.1:8082 \
  --server main:mygame=/var/lib/mygame/srv
```

- `--listen`: public HTTP API, put it behind an HTTPS reverse proxy (the deploy script uses Caddy).
- `--internal`: loopback only; the game server uses it for accounts and match results.
  Never expose it.
- `--server name:game=prefix`: a game server allowed to post results. `prefix.key.der` is that
  server's identity key, the same `--identity` the game server uses. The game server must pass
  `--results-url "http://127.0.0.1:8082/internal/matches?server=name"`.

Migrations run automatically on `serve` (or `dme-api migrate`).

## Admin commands

```sh
dme-api counts                        # row counts
dme-api ban <id> <hours|0> <reason>   # also: mute, matchmaking
dme-api unban <id>
dme-api grant <id> <item> <qty>
```

## Public HTTP API

`GET /health`, `POST /v1/auth/register|login|logout`, `GET|PATCH /v1/me`,
`GET /v1/me/inventory`, `GET /v1/me/matches`, `GET /v1/players/search?q=`,
`GET /v1/players/{id}`, `GET /v1/players/{id}/matches`, `GET /v1/leaderboards/{game}:{stat}`,
`GET|POST /v1/friends`, `POST|DELETE /v1/friends/{id}`.
