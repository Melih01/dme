//! `dme-mcp`: a Model Context Protocol server (stdio) for AI coding agents working with DME.
//!
//! Tools:
//! - `dme_guide`: engine documentation by topic (game rules, server, Godot, backend, deploy).
//! - `dme_new_game`: scaffolds a game project (rules, server binaries, Godot extension, agent
//!   files, MCP config and a one-command deploy script).
//! - `dme_server_status`: latest metrics of a running server (directly or through SSH).
//! - `dme_join_ticket`: signs a join ticket for a server started with `--auth-key`.
//!
//! Also usable without an agent: `dme-mcp new <dir> <name>` scaffolds a project.

mod scaffold;

use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PROTOCOL_VERSION: &str = "2025-06-18";

const GUIDES: &[(&str, &str, &str)] = &[
    ("overview", "What DME is, crates, quick start", include_str!("../../../README.md")),
    ("game", "Writing game rules: the Game trait, ECS, physics, determinism rules, levels", include_str!("../../../docs/game.md")),
    ("server", "Dedicated server, lobby, bots, load tests, flags, join tickets", include_str!("../../../docs/server.md")),
    ("godot", "Godot 4 client: GodotBinding, client_class!, GDScript API", include_str!("../../../docs/godot.md")),
    ("backend", "dme-api: PostgreSQL accounts, friends, history, leaderboards, admin commands", include_str!("../../../docs/backend.md")),
    ("deploy", "Deploying to a remote host with deploy/deploy.sh or a single agent prompt", include_str!("../../../docs/deploy.md")),
    ("agents", "Using DME with Claude Code and Codex: MCP servers, skills, prompts", include_str!("../../../docs/ai-agents.md")),
];

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => serve(),
        Some("new") if args.len() >= 3 => {
            let git = args.get(3).map(String::as_str).unwrap_or(scaffold::DEFAULT_GIT);
            match scaffold::create(std::path::Path::new(&args[1]), &args[2], git) {
                Ok(report) => println!("{report}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Some("--version") => println!("dme-mcp {}", env!("CARGO_PKG_VERSION")),
        _ => {
            eprintln!("usage: dme-mcp                       run the MCP server on stdio");
            eprintln!("       dme-mcp new <dir> <name> [git] scaffold a game project");
            std::process::exit(2);
        }
    }
}

/// Newline-delimited JSON-RPC 2.0 over stdin/stdout.
fn serve() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(batch)) => {
                let replies: Vec<Value> = batch.iter().filter_map(handle).collect();
                if replies.is_empty() {
                    continue;
                }
                Value::Array(replies)
            }
            Ok(message) => match handle(&message) {
                Some(reply) => reply,
                None => continue,
            },
            Err(e) => json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}}),
        };
        if writeln!(out, "{response}").and_then(|_| out.flush()).is_err() {
            break;
        }
    }
}

/// Handles one message; notifications (no `id`) get no reply.
fn handle(message: &Value) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => Ok(call(&params)),
        "resources/list" => Ok(json!({ "resources": [] })),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        _ => Err(json!({"code": -32601, "message": format!("method not found: {method}")})),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
    })
}

fn initialize(params: &Value) -> Value {
    let version = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "dme", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "Tools for DME, a deterministic rollback multiplayer engine. Read dme_guide(topic=\"game\") \
before writing simulation code (determinism rules), dme_guide(topic=\"deploy\") before deploying. \
Use dme_new_game to start a new game project."
    })
}

fn tools() -> Value {
    let topics: Vec<&str> = GUIDES.iter().map(|(name, _, _)| *name).collect();
    let summary: String = GUIDES.iter().map(|(name, about, _)| format!("{name}: {about}. ")).collect();
    json!([
        {
            "name": "dme_guide",
            "description": format!("Returns DME documentation for a topic. {summary}"),
            "inputSchema": {
                "type": "object",
                "properties": { "topic": { "type": "string", "enum": topics } },
                "required": ["topic"]
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "dme_new_game",
            "description": "Creates a new DME game project in an empty or new directory: game rules crate with determinism tests, \
server/bot/load-test/dme-api binaries, Godot 4 extension crate, AGENTS.md/CLAUDE.md, MCP config for Claude Code and Codex, \
a deploy skill and deploy/deploy.sh (one-command SSH deploy). Runs `git init`. Afterwards run `cargo test --release` in it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory to create (absolute, or relative to the server's working directory)" },
                    "name": { "type": "string", "description": "Game name: lowercase letters, digits and underscores, starting with a letter (e.g. space_race)" },
                    "git_url": { "type": "string", "description": "Engine repository URL", "default": scaffold::DEFAULT_GIT }
                },
                "required": ["path", "name"]
            }
        },
        {
            "name": "dme_server_status",
            "description": "Fetches the latest metrics sample (tick time P99, players, matches, CPU, RAM, network counters) from a running \
DME server's --status-port. Give `ssh` (user@host) to query a deployed server through SSH, or `url` for a reachable endpoint.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ssh": { "type": "string", "description": "SSH destination, e.g. root@203.0.113.10 (key-based login)" },
                    "ssh_port": { "type": "integer", "description": "SSH port if not 22" },
                    "port": { "type": "integer", "description": "Status port on the host", "default": 8090 },
                    "url": { "type": "string", "description": "Direct URL instead of SSH, e.g. http://127.0.0.1:8090/status" }
                }
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "dme_join_ticket",
            "description": "Signs a join ticket (hex) for a server started with --auth-key <file> --match-id <id> (non-lobby mode). \
Pass it to a client with --ticket or set_ticket(). Lobby mode issues tickets automatically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key_hex": { "type": "string", "description": "The 64 hex digit key from the --auth-key file" },
                    "match_id": { "type": "integer" },
                    "slot": { "type": "integer", "description": "Player slot, 0-based" },
                    "player_id": { "type": "integer" },
                    "ttl_seconds": { "type": "integer", "default": 300 }
                },
                "required": ["key_hex", "match_id", "slot", "player_id"]
            }
        }
    ])
}

fn call(params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let result = match name {
        "dme_guide" => guide(&args),
        "dme_new_game" => new_game(&args),
        "dme_server_status" => server_status(&args),
        "dme_join_ticket" => join_ticket(&args),
        _ => Err(format!("unknown tool: {name}")),
    };
    match result {
        Ok(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
        Err(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": true }),
    }
}

fn str_arg<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    args.get(name).and_then(Value::as_str).ok_or_else(|| format!("missing string argument `{name}`"))
}

fn u64_arg(args: &Value, name: &str, default: Option<u64>) -> Result<u64, String> {
    match args.get(name) {
        Some(v) => v.as_u64().ok_or_else(|| format!("`{name}` must be a non-negative integer")),
        None => default.ok_or_else(|| format!("missing integer argument `{name}`")),
    }
}

fn guide(args: &Value) -> Result<String, String> {
    let topic = str_arg(args, "topic")?;
    GUIDES
        .iter()
        .find(|(name, _, _)| *name == topic)
        .map(|(_, _, text)| text.to_string())
        .ok_or_else(|| format!("unknown topic `{topic}`"))
}

fn new_game(args: &Value) -> Result<String, String> {
    let path = str_arg(args, "path")?;
    let name = str_arg(args, "name")?;
    let git = args.get("git_url").and_then(Value::as_str).unwrap_or(scaffold::DEFAULT_GIT);
    scaffold::create(std::path::Path::new(path), name, git)
}

fn server_status(args: &Value) -> Result<String, String> {
    let port = u64_arg(args, "port", Some(8090))?;
    if let Some(url) = args.get("url").and_then(Value::as_str) {
        return http_get(url);
    }
    let host = str_arg(args, "ssh").map_err(|_| "give either `ssh` (user@host) or `url`".to_string())?;
    if host.starts_with('-') || host.contains(char::is_whitespace) {
        return Err("invalid ssh destination".into());
    }
    let mut ssh = std::process::Command::new("ssh");
    ssh.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
    if let Some(p) = args.get("ssh_port").and_then(Value::as_u64) {
        ssh.args(["-p", &p.to_string()]);
    }
    // Same extra options as deploy/deploy.sh (e.g. "-i ~/.ssh/game_key").
    if let Ok(extra) = std::env::var("DME_SSH_OPTS") {
        ssh.args(extra.split_whitespace());
    }
    let output = ssh
        .arg(host)
        .arg(format!("curl -fsS --max-time 5 http://127.0.0.1:{port}/status"))
        .output()
        .map_err(|e| format!("could not run ssh: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "status request failed (is the server running with --status-port {port}?): {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Minimal HTTP/1.0 GET for plain `http://` status endpoints.
fn http_get(url: &str) -> Result<String, String> {
    let rest = url.strip_prefix("http://").ok_or("only http:// URLs are supported")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/status"),
    };
    let addr = std::net::ToSocketAddrs::to_socket_addrs(hostport)
        .map_err(|e| format!("cannot resolve {hostport}: {e}"))?
        .next()
        .ok_or_else(|| format!("cannot resolve {hostport}"))?;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| format!("connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    // One write: the status endpoint reads the request with a single read() call.
    let request = format!("GET {path} HTTP/1.0\r\nHost: {hostport}\r\n\r\n");
    stream.write_all(request.as_bytes()).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            // A reset after the response arrived still leaves a complete response.
            Err(_) if !bytes.is_empty() => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    let response = String::from_utf8_lossy(&bytes).into_owned();
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(format!("unexpected response: {}", head.lines().next().unwrap_or("")));
    }
    Ok(body.to_string())
}

fn join_ticket(args: &Value) -> Result<String, String> {
    let hex = str_arg(args, "key_hex")?.trim();
    if hex.len() != 64 {
        return Err("key_hex must be 64 hex digits".into());
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| "key_hex must be hexadecimal")?;
    }
    let slot = u64_arg(args, "slot", None)?;
    let slot = u8::try_from(slot).map_err(|_| "slot must be 0-255")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let expires = now + u64_arg(args, "ttl_seconds", Some(300))?;
    let ticket = sign_ticket(&key, u64_arg(args, "match_id", None)?, slot, u64_arg(args, "player_id", None)?, expires);
    Ok(ticket.iter().map(|b| format!("{b:02x}")).collect())
}

/// Same format as `sim_net::JoinTicket::sign` (checked by a test): match id, slot, player id and
/// expiry (little endian), then a keyed BLAKE3 MAC of those 25 bytes.
fn sign_ticket(key: &[u8; 32], match_id: u64, slot: u8, player_id: u64, expires_unix: u64) -> [u8; 57] {
    let mut out = [0u8; 57];
    out[..8].copy_from_slice(&match_id.to_le_bytes());
    out[8] = slot;
    out[9..17].copy_from_slice(&player_id.to_le_bytes());
    out[17..25].copy_from_slice(&expires_unix.to_le_bytes());
    let mac = blake3::keyed_hash(key, &out[..25]);
    out[25..].copy_from_slice(mac.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_match_the_engine_format() {
        let key = [7u8; 32];
        let engine = sim_net::JoinTicket { match_id: 42, slot: 3, player_id: 1001, expires_unix: 1_900_000_000 }.sign(&key);
        assert_eq!(sign_ticket(&key, 42, 3, 1001, 1_900_000_000), engine);
    }

    #[test]
    fn protocol_basics() {
        let init = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        let list = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 4);
        let guide = call(&json!({"name": "dme_guide", "arguments": {"topic": "deploy"}}));
        assert_eq!(guide["isError"], false);
        let unknown = handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "nope"})).unwrap();
        assert_eq!(unknown["error"]["code"], -32601);
    }
}
