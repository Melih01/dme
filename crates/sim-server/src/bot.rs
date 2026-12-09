//! Headless bot client for a game (game-agnostic; call `sim_server::bot::main::<MyGame>(input_fn)`
//! from a tiny `mygame-bot` binary): plays with scripted inputs and prints network/rollback stats.
//!
//! Usage: <game>-bot [--connect 127.0.0.1:7777] [--seconds 10] [--seed 1] [--quic --cert server.der]
//!                   [--ticket <hex ticket>]
//!
//! With `--quic` it connects over encrypted QUIC and only accepts a server presenting the
//! certificate in the `--cert` file. `--ticket` (only with `--quic`) sends a join ticket.
//!
//! Via the lobby: <game>-bot --lobby match.example.com:7777 --cert server.cert.der --id 5 [--kind touch|gamepad|kbm]
//! Connects to the lobby, queues with a guest key derived from `<id>` (the account is created if
//! missing), and joins the match with the ticket it is assigned. With `--dev` it sends the legacy
//! `dev:<id>` proof instead (the server must be started with `--dev-identity`).

use sim_core::Game;
use sim_net::{ClientConfig, ClientState, NetClient, Transport, UdpTransport};
use sim_quic::QuicClient;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

fn arg<T: std::str::FromStr>(name: &str, default: T) -> T {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Gets an assignment from the lobby; on rejection or timeout the process exits with an error code.
fn queue(lobby: SocketAddr, certificate: &[u8]) -> std::io::Result<sim_platform::Assignment> {
    use sim_platform::lobby::{LobbyClient, LobbyStatus};
    let id: u64 = arg("--id", 1);
    let kind = match arg("--kind", String::from("kbm")).as_str() {
        "touch" => sim_platform::InputKind::Touch,
        "gamepad" => sim_platform::InputKind::Gamepad,
        _ => sim_platform::InputKind::KeyboardMouse,
    };
    let wait: u64 = arg("--queue-seconds", 60);
    let credential = if std::env::args().any(|a| a == "--dev") {
        format!("dev:{id}").into_bytes()
    } else {
        // The bot key is derived from the id: the same `--id` is always the same guest account.
        // It is not secret; bots are for testing only.
        let mut secret = [0xB0u8; 32];
        secret[..8].copy_from_slice(&id.to_le_bytes());
        let mut credential = b"guest".to_vec();
        credential.extend_from_slice(&secret);
        credential
    };
    let mut client = LobbyClient::quic(lobby, certificate, &credential, kind)
        .map_err(std::io::Error::other)?;
    let start = Instant::now();
    let mut shown = u16::MAX;
    loop {
        match client.poll(start.elapsed().as_millis() as u64) {
            LobbyStatus::Assigned(a) => {
                println!("assigned match {}: {} slot {}", a.match_id, a.addr, a.slot);
                return Ok(a);
            }
            LobbyStatus::Rejected(reason) => {
                println!("lobby rejected (reason {reason})");
                std::process::exit(2);
            }
            LobbyStatus::Queued { waiting } if waiting != shown => {
                shown = waiting;
                println!("queued; waiting {waiting}");
            }
            _ => {}
        }
        if start.elapsed().as_secs() >= wait {
            println!("no match found ({wait} s)");
            std::process::exit(3);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Scripted input: `(seed, slot, tick)` -> the input for that tick.
pub type BotInput<G> = fn(u32, u32, u32) -> <G as Game>::Input;

/// Entry point of the bot binary; reads the command line and plays game `G` with `bot_input`.
pub fn main<G: Game>(bot_input: BotInput<G>) -> std::io::Result<()> {
    let lobby: String = arg("--lobby", String::new());
    if !lobby.is_empty() {
        // May also be a domain name (e.g. match.example.com:7777).
        let Some(lobby) = std::net::ToSocketAddrs::to_socket_addrs(&lobby).ok().and_then(|mut a| a.next()) else {
            eprintln!("could not resolve --lobby address");
            std::process::exit(2);
        };
        let cert_path: String = arg("--cert", String::new());
        if cert_path.is_empty() {
            eprintln!("--lobby requires --cert <file>");
            std::process::exit(2);
        }
        let certificate = std::fs::read(&cert_path)?;
        let assignment = queue(lobby, &certificate)?;
        let transport = QuicClient::connect(assignment.addr, &certificate).map_err(std::io::Error::other)?;
        let config = ClientConfig { ticket: Some(assignment.ticket), ..ClientConfig::default() };
        return run::<G, _>(NetClient::new(transport, sim_quic::Server, config), bot_input);
    }
    let server: SocketAddr = arg("--connect", "127.0.0.1:7777".parse().unwrap());

    if std::env::args().any(|a| a == "--quic") {
        let cert_path: String = arg("--cert", String::new());
        if cert_path.is_empty() {
            eprintln!("--quic requires --cert <file>");
            std::process::exit(2);
        }
        let certificate = std::fs::read(&cert_path)?;
        let transport = QuicClient::connect(server, &certificate).map_err(std::io::Error::other)?;
        let mut config = ClientConfig::default();
        let ticket_hex: String = arg("--ticket", String::new());
        if !ticket_hex.is_empty() {
            let Some(ticket) = sim_net::ticket_from_hex(&ticket_hex) else {
                eprintln!("invalid ticket: expected {} hex digits", sim_net::TICKET_LEN * 2);
                std::process::exit(2);
            };
            config.ticket = Some(ticket);
        }
        run::<G, _>(NetClient::new(transport, sim_quic::Server, config), bot_input)
    } else {
        let transport = UdpTransport::bind("0.0.0.0:0")?;
        run::<G, _>(NetClient::new(transport, server, ClientConfig::default()), bot_input)
    }
}

fn run<G: Game, T: Transport>(mut client: NetClient<G, T>, bot_input: BotInput<G>) -> std::io::Result<()> {
    let seconds: u64 = arg("--seconds", 10);
    let seed: u32 = arg("--seed", 1);

    let start = Instant::now();
    loop {
        let now = start.elapsed().as_millis() as u64;
        let slot = client.slot().unwrap_or(0) as u32;
        client.update(now, &mut |tick| bot_input(seed, slot, tick));
        if let ClientState::Rejected(reason) = client.state() {
            println!("server rejected (reason {reason})");
            std::process::exit(2);
        }
        if now >= seconds * 1000 {
            break;
        }
        // ~60 Hz frame loop.
        std::thread::sleep(Duration::from_millis(16));
    }

    let n = client.stats();
    let slot = client.slot().unwrap_or(255);
    let Some(s) = client.session() else {
        println!("could not join a match: state={:?}", client.state());
        std::process::exit(3);
    };
    let r = s.stats();
    println!(
        "player {slot} state={:?} verified={} predicted={} rtt={:.0}ms checksums ok={} desyncs={} rollbacks={} avg rollback={:.1} max={} stalls={}",
        client.state(),
        s.verified_tick(),
        s.predicted_tick(),
        n.rtt_ms,
        n.checksums_ok,
        n.desyncs,
        r.rollbacks,
        r.resim_ticks as f32 / r.rollbacks.max(1) as f32,
        r.max_rollback,
        n.stalls,
    );
    // Exit with an error code if a desync was seen or no checksum was ever verified.
    let failed = n.desyncs > 0 || n.checksums_ok == 0;
    client.disconnect();
    if failed {
        std::process::exit(1);
    }
    Ok(())
}
