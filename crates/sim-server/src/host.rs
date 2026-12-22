//! Headless, authoritative server for a game (game-agnostic; call `sim_server::host::main::<MyGame>()`
//! from a tiny `mygame-server` binary).
//!
//! Usage: <game>-server [--port 7777] [--players 2] [--seed 1] [--seconds 0] [--replay file]
//!                      [--quic --cert-out server.der | --quic --identity prefix]
//!                      [--auth-key key.hex --match-id 1]
//!
//! The default transport is plain UDP (unencrypted; development only). With `--quic` the server
//! listens on encrypted QUIC, generates a self-signed certificate and writes it (DER) to the file
//! given by `--cert-out`. Clients only connect to a server presenting this certificate; the file
//! must be distributed to clients over a secure channel (e.g. embedded in the game).
//!
//! `--identity prefix` uses a persistent identity: `prefix.cert.der` and `prefix.key.der` are
//! loaded if present, otherwise generated and written, so the certificate stays the same across
//! restarts. The key file must be kept secret.
//!
//! With `--auth-key file` (64 hex digits = 32 bytes) the server only accepts players presenting a
//! join ticket signed with this key, matching `--match-id` and not expired. Since the ticket
//! authorizes its bearer, it can only be used together with `--quic`.
//!
//! Lobby mode: <game>-server --lobby --identity prefix [--port 7777] [--players 2] [--min-players N]
//!                           [--fill-wait 8] [--public-ip 0.0.0.0]
//!                           [--match-ports 7800-7900] [--accounts file | --accounts-url http://127.0.0.1:8082] [--dev-identity] [--seconds 0]
//!
//! Matchmaking lobby and match servers in one process: players connect to the lobby (QUIC) and
//! queue; when the pool is full (`--players` players), or at least `--min-players` players have
//! waited `--fill-wait` seconds, the process opens a match on a new port and gives the players
//! signed tickets. The ticket key is derived from the server identity's private key. `--public-ip`
//! is announced to clients as the match address; if omitted, clients use the address they reached
//! the lobby on. Matches open on random UDP ports; with `--match-ports` only within that range
//! (inclusive), so the firewall only needs the lobby port and that range open. When the range is
//! exhausted, new players wait in the queue until a match ends.
//!
//! Players join with a guest account (a secret key stored on the device; see `sim_platform::social`):
//! they add friends, create rooms and join rooms. In production, accounts, names, friendships and
//! bans live in the backend given by `--accounts-url` (the `dme-api` internal endpoint, PostgreSQL;
//! see `sim_platform::remote`), and banned players cannot enter the lobby or queue. Otherwise the
//! `--accounts` file (default `<game>-accounts.db`, development) is used. Rooms are in memory.
//! `--dev-identity` also accepts `dev:<number>` proofs for tests (provides no security; never use
//! in production).
//!
//! Production options (both modes):
//!   --status-port 8090        GET /status -> latest metrics sample (JSON)
//!   --metrics-log file.jsonl  one line per 5 s sample (tick P99, CPU, RAM, network counters)
//! Lobby mode only:
//!   --max-seconds 600         match time limit; when reached, the result is read from the server's simulation
//!   --start-timeout 60        a match closes if not every player has connected within this many seconds
//!   --results-dir dir         each match's replay and signed result (`<start>-<id>.replay|json`)
//!   --results-url url         posts results to the backend (e.g. http://127.0.0.1:8082/internal/matches?server=eu1)
//!
//! Cluster (lobby and matches on different machines, see `sim_platform::cluster`):
//!   lobby:      --cluster-listen 0.0.0.0:7795 [--local-fallback]
//!               match hosts register on this TCP port; matches go to the least loaded host. With
//!               `--local-fallback` matches still open in the lobby process when no host has room.
//!               The status page lists the hosts under `hosts`.
//!   match host: <game>-server --match-host --identity prefix --lobby-control <lobby>:7795
//!                             --match-ports 8000-8099 [--public-ip <ip>] [--name m1] [--capacity N]
//!                             [--drain-file path] [--exit-when-drained] [--status-port 8092]
//!               Same identity files as the lobby. `--public-ip` is announced to players (default:
//!               the address the host reaches the lobby from). While `--drain-file` exists the host
//!               takes no new matches; with `--exit-when-drained` it exits once its matches ended.
//!
//! Example:
//!   mygame-server --lobby --identity srv --port 7777 --public-ip <public IP>
//!       --match-ports 7900-7999 --status-port 8090 --metrics-log /var/lib/dme/metrics-mygame.jsonl
//!       --results-dir /var/lib/dme/results-mygame --results-url http://127.0.0.1:8082/internal/matches?server=eu1

use sim_core::{Game, SessionConfig};
use sim_net::{Auth, NetServer, ServerConfig, Transport, UdpTransport};
use sim_quic::{Identity, QuicServer};
use std::time::{Duration, Instant};

fn arg<T: std::str::FromStr>(name: &str, default: T) -> T {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn flag(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

/// Reads a key file containing 64 hex digits.
fn read_key(path: &str) -> std::io::Result<[u8; 32]> {
    let text = std::fs::read_to_string(path)?;
    let hex = text.trim();
    let bad = || std::io::Error::other("key file must contain 64 hex digits");
    if hex.len() != 64 || !hex.is_ascii() {
        return Err(bad());
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
    }
    Ok(key)
}

/// Loads `prefix.cert.der` / `prefix.key.der`; if missing, generates and writes a new identity.
fn load_or_create_identity(prefix: &str) -> std::io::Result<Identity> {
    let cert_path = format!("{prefix}.cert.der");
    let key_path = format!("{prefix}.key.der");
    match (std::fs::read(&cert_path), std::fs::read(&key_path)) {
        (Ok(certificate), Ok(key)) => Ok(Identity { certificate, key }),
        (Err(_), Err(_)) => {
            let identity = Identity::generate().map_err(std::io::Error::other)?;
            std::fs::write(&cert_path, &identity.certificate)?;
            std::fs::write(&key_path, &identity.key)?;
            println!("generated new server identity: {cert_path} (distribute), {key_path} (secret)");
            Ok(identity)
        }
        // If only one exists, stop instead of overwriting: a missing file indicates a mistake.
        _ => Err(std::io::Error::other(format!("only one of {cert_path} and {key_path} exists"))),
    }
}

/// Lobby mode: matchmaking + match hosting.
fn run_lobby<G: Game>(port: u16, players: u8) -> std::io::Result<()>
where
    NetServer<G, UdpTransport>: Send,
    NetServer<G, QuicServer>: Send,
{
    let identity_prefix: String = arg("--identity", String::new());
    if identity_prefix.is_empty() {
        eprintln!("--lobby requires --identity <prefix>");
        std::process::exit(2);
    }
    let identity = load_or_create_identity(&identity_prefix)?;
    let match_ports = match arg("--match-ports", String::new()) {
        range if range.is_empty() => None,
        range => match range.split_once('-').map(|(a, b)| (a.parse::<u16>(), b.parse::<u16>())) {
            Some((Ok(first), Ok(last))) if first > 0 && first <= last => Some((first, last)),
            _ => {
                eprintln!("--match-ports must be in first-last form (e.g. 7800-7900)");
                std::process::exit(2);
            }
        },
    };
    let results_dir: String = arg("--results-dir", String::new());
    if !results_dir.is_empty() {
        std::fs::create_dir_all(&results_dir)?;
    }
    let results_url: String = arg("--results-url", String::new());
    if !results_url.is_empty() {
        if results_dir.is_empty() {
            eprintln!("--results-url also requires --results-dir (results are written to disk first)");
            std::process::exit(2);
        }
        crate::results::start(results_dir.clone().into(), results_url);
    }
    // File names start with the process start time: even though a restarted server counts match
    // numbers from scratch, old results are not overwritten.
    let run = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let config = sim_platform::MatchmakerConfig {
        players_per_match: players,
        bind_ip: std::net::Ipv4Addr::UNSPECIFIED.into(),
        public_ip: arg("--public-ip", std::net::Ipv4Addr::UNSPECIFIED.into()),
        match_ports,
        ticket_lifetime_secs: 120,
        checksum_interval: 30,
        client_timeout_ms: 5000,
        limits: sim_net::host::MatchLimits {
            max_seconds: arg("--max-seconds", 0),
            start_timeout_ms: arg("--start-timeout", 60u64).saturating_mul(1000),
            ..Default::default()
        },
    };
    // Seeds are derived from the secret key and the time: account and room ids cannot be guessed
    // from outside (nobody without the code can enter a private room).
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos());
    let mut mix = identity.key.clone();
    mix.extend_from_slice(&nanos.to_le_bytes());
    let digest = sim_platform::lobby::ticket_key(&sim_quic::Identity { certificate: Vec::new(), key: mix });
    let seed = u64::from_le_bytes(digest[..8].try_into().unwrap());
    let social_seed = u64::from_le_bytes(digest[8..16].try_into().unwrap());
    let min_players: u8 = arg("--min-players", players);
    let fill_wait: u64 = arg("--fill-wait", 8);
    // Accounts: in the PostgreSQL backend (dme-api internal endpoint) if `--accounts-url` is
    // given, otherwise in a local file (development).
    let accounts_url: String = arg("--accounts-url", String::new());
    let accounts_path: String = arg("--accounts", format!("{}-accounts.db", G::NAME));
    let accounts: Box<dyn sim_platform::accounts::AccountStore> = if accounts_url.is_empty() {
        Box::new(sim_platform::accounts::Accounts::open(std::path::Path::new(&accounts_path))?)
    } else {
        Box::new(sim_platform::remote::RemoteAccounts::new(&accounts_url))
    };
    let accounts_label = if accounts_url.is_empty() { accounts_path.clone() } else { accounts_url.clone() };
    let dev = flag("--dev-identity");
    let provider: Box<dyn sim_platform::IdentityProvider + Send> =
        if dev { Box::new(sim_platform::DevIdentity) } else { Box::new(sim_platform::NoIdentity) };
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let mut lobby: sim_platform::lobby::LobbyServer<G, _> = sim_platform::lobby::LobbyServer::quic(addr, &identity, provider, config, seed)
        .map_err(std::io::Error::other)?
        .with_account_store(accounts, social_seed)
        .with_fill(min_players, fill_wait);
    let cluster_listen: String = arg("--cluster-listen", String::new());
    if !cluster_listen.is_empty() {
        let Ok(cluster_addr) = cluster_listen.parse::<std::net::SocketAddr>() else {
            eprintln!("--cluster-listen must be an address such as 0.0.0.0:7795");
            std::process::exit(2);
        };
        let cluster = sim_platform::cluster::ClusterServer::bind(cluster_addr, sim_platform::cluster::cluster_key(&identity.key))?;
        let fallback = flag("--local-fallback");
        println!(
            "cluster: match hosts register on TCP {}; matches in this process when no host has room: {}",
            cluster.local_addr(),
            if fallback { "yes" } else { "no" }
        );
        lobby = lobby.with_cluster(cluster, fallback);
    }
    println!(
        "{}-server lobby listening on QUIC at {}; quick match: {min_players}-{players} players per match; accounts: {accounts_label} ({} accounts); dev identity: {}",
        G::NAME,
        lobby.local_addr(),
        lobby.social_stats().accounts,
        if dev { "on" } else { "off" }
    );

    let seconds: u64 = arg("--seconds", 0);
    let start = Instant::now();
    let mut last_report = u64::MAX;
    let mut last_hosts = u64::MAX;
    let mut last_summary = (0, 0, sim_platform::social::SocialStats::default());
    loop {
        let now = start.elapsed().as_millis() as u64;
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // If a match cannot be opened (e.g. no ports left) players stay queued; the lobby keeps running.
        match lobby.update(now, unix) {
            Ok(reports) => {
                for (id, r) in reports {
                    report_match(run, id, &r, &results_dir)?;
                }
            }
            Err(e) => eprintln!("failed to open match: {e}"),
        }
        if now / 1000 != last_hosts {
            last_hosts = now / 1000;
            if let Some(cluster) = lobby.matchmaker().cluster() {
                crate::status::set_hosts(cluster.hosts_json());
            }
            crate::status::set_online(&lobby.online_players());
        }
        // The status line is printed once a minute and whenever something changes (keeps the log small).
        let summary = (lobby.waiting(), lobby.matchmaker().running_matches(), lobby.social_stats());
        if now / 60_000 != last_report || summary != last_summary {
            last_report = now / 60_000;
            last_summary = summary;
            println!(
                "t={:>4}s waiting={} open matches={} {:?} {:?}",
                now / 1000,
                lobby.waiting(),
                lobby.matchmaker().running_matches(),
                lobby.stats(),
                lobby.social_stats()
            );
        }
        if seconds > 0 && now >= seconds * 1000 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    lobby.save()?;
    for (id, r) in lobby.shutdown() {
        report_match(run, id, &r, &results_dir)?;
    }
    Ok(())
}

/// Logs a finished match; if a directory is given, stores its replay and signed result.
fn report_match(run: u64, id: u64, r: &sim_net::host::MatchReport, results_dir: &str) -> std::io::Result<()> {
    println!(
        "match {id} finished: tick={} final state hash={:032x} missed inputs={} tick p99={}µs max={}µs desync reports={} corrected inputs={} rate limited={}",
        r.ticks,
        r.final_hash,
        r.missed_inputs,
        r.tick_p99_us,
        r.tick_max_us,
        r.stats.desync_reports,
        r.stats.inputs_invalid,
        r.stats.rate_limited
    );
    if let Some(json) = &r.result_json {
        println!("result {json}");
    }
    if !results_dir.is_empty() {
        let dir = std::path::Path::new(results_dir);
        std::fs::write(dir.join(format!("{run}-{id}.replay")), &r.replay)?;
        if let Some(json) = &r.result_json {
            // Written under a temporary name first: the courier never reads a partial file.
            let tmp = dir.join(format!("{run}-{id}.json.tmp"));
            std::fs::write(&tmp, json)?;
            std::fs::rename(&tmp, dir.join(format!("{run}-{id}.json")))?;
        }
    }
    Ok(())
}

/// Match host mode: runs the matches a remote lobby places here.
fn run_match_host<G: Game>(latest: std::sync::Arc<std::sync::Mutex<sim_net::metrics::Sample>>) -> std::io::Result<()>
where
    NetServer<G, UdpTransport>: Send,
    NetServer<G, QuicServer>: Send,
{
    let identity_prefix: String = arg("--identity", String::new());
    let lobby_control: String = arg("--lobby-control", String::new());
    let ports = arg("--match-ports", String::new());
    let ports = ports.split_once('-').map(|(a, b)| (a.parse::<u16>(), b.parse::<u16>()));
    let (Some((Ok(first), Ok(last))), false, false) = (ports, identity_prefix.is_empty(), lobby_control.is_empty()) else {
        eprintln!("--match-host requires --identity <prefix>, --lobby-control <host:port> and --match-ports first-last");
        std::process::exit(2);
    };
    if first == 0 || first > last {
        eprintln!("--match-ports must be in first-last form (e.g. 8000-8099)");
        std::process::exit(2);
    }
    let identity = load_or_create_identity(&identity_prefix)?;
    let range = (last - first) as u32 + 1;
    let capacity: u16 = arg("--capacity", range.min(u16::MAX as u32) as u16).min(range.min(u16::MAX as u32) as u16);
    let default_name = std::fs::read_to_string("/etc/hostname").map(|n| n.trim().to_string()).unwrap_or_default();
    let name: String = arg("--name", if default_name.is_empty() { "match-host".to_string() } else { default_name });
    let info = sim_platform::cluster::HostInfo {
        name: name.chars().take(64).collect(),
        public_ip: arg("--public-ip", std::net::Ipv4Addr::UNSPECIFIED.into()),
        first_port: first,
        last_port: last,
        capacity,
    };
    // Seeds and session secrets come from the secret key and the time, as in the lobby.
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos());
    let mut mix = identity.key.clone();
    mix.extend_from_slice(&nanos.to_le_bytes());
    let digest = sim_platform::lobby::ticket_key(&Identity { certificate: Vec::new(), key: mix });
    let seed = u64::from_le_bytes(digest[..8].try_into().unwrap());
    let mut host: sim_platform::cluster::MatchHost<G> = sim_platform::cluster::MatchHost::new(
        &lobby_control,
        sim_platform::cluster::cluster_key(&identity.key),
        sim_platform::lobby::ticket_key(&identity),
        Some(identity),
        info.clone(),
        std::net::Ipv4Addr::UNSPECIFIED.into(),
        seed,
    );
    println!(
        "{}-server match host {}: lobby {lobby_control}, matches on UDP {first}-{last}, capacity {capacity}, announced address {}",
        G::NAME,
        info.name,
        if info.public_ip.is_unspecified() { "as seen by the lobby".to_string() } else { info.public_ip.to_string() }
    );
    let drain_file: String = arg("--drain-file", String::new());
    let exit_when_drained = flag("--exit-when-drained");
    let seconds: u64 = arg("--seconds", 0);
    let start = Instant::now();
    let mut last_check = u64::MAX;
    let mut last_summary = (usize::MAX, false, false);
    loop {
        let now = start.elapsed().as_millis() as u64;
        if now / 1000 != last_check {
            last_check = now / 1000;
            if !drain_file.is_empty() {
                let draining = std::path::Path::new(&drain_file).exists();
                if draining != host.draining() {
                    println!("{}", if draining { "draining: no new matches" } else { "drain lifted: taking matches" });
                    host.set_draining(draining);
                }
            }
            let cpu = latest.lock().unwrap().cpu_pct.unwrap_or(0.0);
            host.set_cpu_permille((cpu * 10.0).max(0.0) as u32);
        }
        for (id, r) in host.update() {
            report_match(0, id, &r, "")?;
        }
        let summary = (host.running(), host.is_connected(), host.draining());
        if summary != last_summary {
            last_summary = summary;
            println!("t={:>4}s open matches={} lobby connected={} draining={}", now / 1000, summary.0, summary.1, summary.2);
        }
        if exit_when_drained && host.draining() && host.running() == 0 {
            println!("drained; exiting");
            // One more round so the last reports leave the buffers.
            for _ in 0..50 {
                host.update();
                std::thread::sleep(Duration::from_millis(10));
            }
            return Ok(());
        }
        if seconds > 0 && now >= seconds * 1000 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    for (id, r) in host.shutdown() {
        report_match(0, id, &r, "")?;
    }
    Ok(())
}

/// Starts the metrics sampler and, if requested, the status page.
fn start_status() -> std::io::Result<std::sync::Arc<std::sync::Mutex<sim_net::metrics::Sample>>> {
    crate::status::start(arg("--status-port", 0), &arg("--metrics-log", String::new()))
}

/// Entry point of the server binary; reads the command line and hosts game `G`.
pub fn main<G: Game>() -> std::io::Result<()>
where
    NetServer<G, UdpTransport>: Send,
    NetServer<G, QuicServer>: Send,
{
    let port: u16 = arg("--port", 7777);
    let players: u8 = arg("--players", 2);
    let seed: u64 = arg("--seed", 1);
    let latest = start_status()?;
    if flag("--lobby") {
        return run_lobby::<G>(port, players);
    }
    if flag("--match-host") {
        return run_match_host::<G>(latest);
    }

    let config = ServerConfig {
        session: SessionConfig { seed, players },
        checksum_interval: 30,
        timeout_ms: 5000,
        // Development server: the token seed is derived from the process start time.
        token_seed: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1),
        auth: None,
    };
    let auth_key: String = arg("--auth-key", String::new());
    let mut config = config;
    if !auth_key.is_empty() {
        if !flag("--quic") {
            eprintln!("--auth-key can only be used with --quic (tickets must not travel unencrypted)");
            std::process::exit(2);
        }
        config.auth = Some(Auth { key: read_key(&auth_key)?, match_id: arg("--match-id", 1) });
    }

    if flag("--quic") {
        let cert_out: String = arg("--cert-out", String::new());
        let identity_prefix: String = arg("--identity", String::new());
        if cert_out.is_empty() == identity_prefix.is_empty() {
            eprintln!("--quic requires either --cert-out <file> or --identity <prefix> (exactly one)");
            std::process::exit(2);
        }
        let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
        let transport = if identity_prefix.is_empty() {
            let t = QuicServer::bind(addr).map_err(std::io::Error::other)?;
            std::fs::write(&cert_out, t.certificate())?;
            t
        } else {
            QuicServer::bind_with(addr, &load_or_create_identity(&identity_prefix)?).map_err(std::io::Error::other)?
        };
        println!(
            "{}-server listening on QUIC at {}; waiting for {players} players; ticket verification: {}",
            G::NAME,
            transport.local_addr(),
            if config.auth.is_some() { "on" } else { "off" }
        );
        run::<G, _>(NetServer::new(transport, config), players)
    } else {
        let transport = UdpTransport::bind(("0.0.0.0", port))?;
        println!(
            "{}-server listening on plain UDP at {} (unencrypted); waiting for {players} players",
            G::NAME,
            transport.local_addr()?
        );
        run::<G, _>(NetServer::new(transport, config), players)
    }
}

fn run<G: Game, T: Transport>(mut server: NetServer<G, T>, players: u8) -> std::io::Result<()> {
    let seconds: u64 = arg("--seconds", 0);
    let replay_path: String = arg("--replay", String::new());

    let start = Instant::now();
    let mut last_report = 0;
    let mut announced = false;
    let mut meter = sim_net::metrics::MatchMeter::start();
    loop {
        let now = start.elapsed().as_millis() as u64;
        // Ticket expiry is checked against the wall clock.
        server.set_wall_clock(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        );
        let before = server.session().tick();
        let t0 = Instant::now();
        server.update(now);
        let advanced = server.session().tick() - before;
        if advanced > 0 {
            let us = t0.elapsed().as_micros() as u64 / advanced as u64;
            for _ in 0..advanced {
                meter.tick(us);
            }
        }
        meter.update(server.connected_players(), &server.stats(), server.session().missed_inputs());
        if server.started() && !announced {
            announced = true;
            println!("match started");
        }
        if now / 2000 != last_report {
            last_report = now / 2000;
            let s = server.session();
            println!(
                "t={:>4}s tick={:>6} connected={}/{} missed inputs={} {:?}",
                now / 1000,
                s.tick(),
                server.connected_players(),
                players,
                s.missed_inputs(),
                server.stats()
            );
        }
        if seconds > 0 && now >= seconds * 1000 {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    if server.started() {
        server.session_mut().finish_time_up();
    }
    if let Some(result) = server.match_result(0) {
        println!("result (server simulation): {:?}", result.players);
    }
    let s = server.session();
    println!("finished: tick={} final state hash={:032x} tick p99={}µs", s.tick(), s.sim().hash(), meter.percentile(0.99));
    if !replay_path.is_empty() {
        std::fs::write(&replay_path, s.replay().encode())?;
        println!("replay written: {replay_path}");
    }
    Ok(())
}
