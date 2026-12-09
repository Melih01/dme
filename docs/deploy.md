# Deploying a game server

Projects created with the `dme_new_game` MCP tool include `deploy/deploy.sh`, which deploys
the game server (and optionally the `dme-api` backend) to a Debian 12+ or Ubuntu 22.04+ host
over SSH in one command:

```sh
deploy/deploy.sh --host root@203.0.113.10 --players 4 --min-players 2 --max-seconds 600 \
  --with-api --domain api.example.com
```

## What it does

1. Copies your sources and **vendors every dependency** (`cargo vendor`). The host builds
   offline and needs no access to the engine's git repository or any token.
2. On the host: installs build tools and Rust (in `/opt/rust`), adds a swap file on small
   machines, builds in release mode and installs binaries to `/opt/<game>/bin`.
3. Creates a `<game>` system user and the hardened systemd service `<game>-server` (lobby mode,
   state in `/var/lib/<game>`).
4. With `--with-api`: installs PostgreSQL (Unix-socket peer authentication, no password),
   creates the database and runs `<game>-api` (`dme-api`), wired to the game server for
   accounts and signed match results.
5. With `--domain`: serves the public API over HTTPS with Caddy (automatic certificates).
6. Opens the UDP ports in `ufw` when it is active, health-checks every service and downloads
   the server certificate to `deploy/out/<host>.cert.der`. Clients must embed it.

Re-running deploys a new version: binaries are rebuilt and services restarted; the identity
(`/var/lib/<game>/srv.cert.der` / `srv.key.der`), accounts and database are kept.

| Option | Default | |
|---|---|---|
| `--host user@host` | (required) | SSH key login as root or a passwordless-sudo user |
| `--port` | 7777 | Lobby UDP port |
| `--match-ports` | 7800-7899 | Match UDP range |
| `--players`, `--min-players`, `--fill-wait` | 2, = players, 8 | Match size and early start |
| `--max-seconds` | 0 | Match time limit (needed for results and Elo) |
| `--status-port` | 8090 | Metrics endpoint; keep it closed to the internet |
| `--with-api`, `--domain` | off | Backend and HTTPS |
| `--dry-run` | | Show the plan only |

## Prerequisites

- A host with outbound HTTPS, 1+ vCPU and 2+ GB RAM (the build adds swap below 3 GB).
- SSH key access: `ssh-copy-id root@203.0.113.10`.
- Cloud firewall (security group) allowing UDP on the lobby port and the match range, plus TCP
  80/443 with `--domain`.

## Deploying with a single Codex or Claude prompt

Projects created by `dme_new_game` ship a `deploy` skill for both agents
(`.claude/skills/deploy/SKILL.md` and `.agents/skills/deploy/SKILL.md`) plus `AGENTS.md`. The
skill runs the tests, checks SSH access, runs the script, verifies the server with the
`dme_server_status` MCP tool and reports the address and certificate. So one prompt is enough:

```sh
claude -p "Deploy the server to root@203.0.113.10 with 4 players per match and the backend on api.example.com" \
  --allowedTools "Bash,Read,Skill,mcp__dme__dme_server_status"
codex exec --sandbox danger-full-access "Deploy the server to root@203.0.113.10 with 4 players per match and the backend on api.example.com"
```

Or interactively: open `claude` / `codex` in the project and write the same sentence.

Deploying needs SSH, network access and writes outside the project (`~/.cargo`), so Codex has to
run without its sandbox (`--sandbox danger-full-access`, or approve the commands interactively),
and Claude Code needs `Bash` allowed. Only do this in a project you trust.

## Operating

```sh
ssh root@host journalctl -u <game>-server -f          # logs
ssh root@host curl -s 127.0.0.1:8090/status           # metrics (or the dme_server_status tool)
ssh root@host systemctl restart <game>-server
ssh root@host sudo -u <game> env DATABASE_URL='postgres://<game>@localhost/<game>?host=/var/run/postgresql' /opt/<game>/bin/dme-api ban 42 24 cheating
```

Replays and results accumulate in `/var/lib/<game>/results`, metrics in `metrics.jsonl`;
rotate or prune them as needed. Back up the PostgreSQL database (`pg_dump <game>`) and
`/var/lib/<game>/srv.*.der`.
