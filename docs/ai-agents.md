# Using DME with Claude Code and Codex

DME ships everything an AI coding agent needs to build, test and deploy a game with short
prompts: an MCP server that knows the engine, agent instruction files, a deploy skill and a
one-command deploy script.

## 1. Install the `dme` MCP server

```sh
cargo install --git https://github.com/Melih01/dme dme-mcp
```

While the repository is private, cargo needs your git credentials:
`CARGO_NET_GIT_FETCH_WITH_CLI=true cargo install --git ... dme-mcp`.

| Tool | What it does |
|---|---|
| `dme_new_game` | Scaffolds a complete game project (see below) |
| `dme_guide` | Engine docs by topic: `overview`, `game`, `server`, `godot`, `backend`, `deploy`, `agents` |
| `dme_server_status` | Live metrics of a running server (through SSH or a URL) |
| `dme_join_ticket` | Signs a join ticket for servers started with `--auth-key` |

Without an agent: `dme-mcp new ./space_race space_race` creates the same project.

## 2. Register it with your agent (user-wide, to start new projects)

```sh
claude mcp add --scope user dme -- dme-mcp
codex mcp add dme -- dme-mcp
```

Then: *"Create a new DME game called space_race in ~/games/space_race where players push each
other off a platform."* The agent calls `dme_new_game`, reads `dme_guide`, edits the rules and
runs the tests.

## 3. What a generated project contains

| File | For |
|---|---|
| `AGENTS.md` | Codex (and most agents): layout, commands, determinism rules, deploy |
| `CLAUDE.md` | Claude Code; imports `AGENTS.md` |
| `.mcp.json`, `.claude/settings.json` | Claude Code project MCP servers: `dme`, `context7`, `github` |
| `.codex/config.toml` | The same MCP servers for Codex (trusted projects) |
| `.claude/skills/deploy`, `.agents/skills/deploy` | The deploy skill for Claude Code and Codex |
| `deploy/deploy.sh` | One-command SSH deploy (see `deploy` guide) |

Recommended MCP servers, already configured in generated projects:

- **dme**: engine docs, scaffolding, server status, tickets.
- **Context7** (`https://mcp.context7.com/mcp`): up-to-date docs and examples for the libraries
  DME builds on (rapier3d, godot-rust/gdext, quinn, sqlx, axum, tokio). No key needed; a free API
  key raises rate limits.
- **GitHub** (`https://api.githubcopilot.com/mcp/`): issues, pull requests, releases, CI. Set a
  personal access token in `GITHUB_PAT`, or remove the entry.

## 4. Typical prompts

- *"Add a dash ability on button 2 with a 90-tick cooldown, keep it deterministic and add a test."*
- *"Run the server locally and connect two bots, then show me the status metrics."*
- *"Deploy to root@203.0.113.10 with 4 players per match and the backend on api.example.com."*
- *"Is the production server healthy?"* (uses `dme_server_status`)

Non-interactive (CI or a single command):

```sh
claude -p "Deploy to root@203.0.113.10 with 4 players per match" --allowedTools "Bash,Read,Skill,mcp__dme__dme_server_status"
codex exec --sandbox danger-full-access "Deploy to root@203.0.113.10 with 4 players per match"
```

Deploying needs SSH and network access, hence `--sandbox danger-full-access` for Codex. See the
`deploy` guide for prerequisites (SSH key access, firewall).
