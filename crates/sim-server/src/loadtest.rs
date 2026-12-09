//! Load test: many headless bots that behave like real players without rendering anything.
//! Call `sim_server::loadtest::main::<MyGame>(input_fn)` from a tiny `mygame-loadtest` binary.
//!
//! Each bot connects to the lobby (QUIC), queues, joins the match with the ticket it receives and,
//! for the whole match, does everything a real client does: sends input, receives frames, runs the
//! rollback simulation and compares state checksums with the server's. Bots are spread across a
//! few worker threads.
//!
//! Bots must run on a **different machine** from the game server; on the same machine they share
//! the server's CPU and the measurement becomes meaningless.
//!
//! Usage:
//!   <game>-loadtest --cert srv.cert.der [--lobby match.example.com:7777]
//!       [--profile basic|normal|load|stress|capacity|soak] [--bots N] [--seconds S]
//!       [--ramp-seconds R] [--threads T] [--status http://127.0.0.1:8090/status (SSH tunnel)]
//!       [--report result.json] [--id-base 1000000]
//!
//! Profiles (bots / duration): basic 50/15 min, normal 100/30 min, load 250/30 min, stress 500/60 min,
//! capacity 1000/60 min, soak: the safe capacity given with `--bots` / 24 hours.
//!
//! If the server was started with `--status-port`, CPU, RAM and tick time are read from there and
//! the result is compared against targets: CPU < 70%, RAM < 75%, tick P99 < 8 ms (deadline
//! 16.67 ms), packet loss < 1%, zero desyncs, no steadily growing RAM. If all targets hold, the
//! process exits with 0.

use crate::bot::BotInput;
use crate::status::{fetch, json_number};
use sim_platform::lobby::{LobbyClient, LobbyStatus};
use sim_core::Game;
use sim_net::{ClientConfig, ClientState, NetClient};
use sim_quic::QuicClient;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Default matchmaking host (override with `--lobby`).
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Default lobby port and status port.
pub fn default_ports(_game: &str) -> (u16, u16) {
    (7777, 8090)
}

/// Targets (60 Hz server).
pub const TARGET_CPU_PCT: f64 = 70.0;
pub const TARGET_MEM_PCT: f64 = 75.0;
pub const TARGET_TICK_P99_US: f64 = 8_000.0;
pub const TICK_DEADLINE_US: f64 = 16_667.0;
pub const TARGET_LOSS_PCT: f64 = 1.0;
/// A RAM slope below this counts as "no steady growth" (percent of mean RSS per hour).
pub const TARGET_RAM_GROWTH_PCT_PER_HOUR: f64 = 2.0;

fn arg<T: std::str::FromStr>(name: &str, default: T) -> T {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn has_arg(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

/// Profile -> (bot count, seconds).
pub fn profile(name: &str) -> Option<(usize, u64)> {
    Some(match name {
        "basic" => (50, 15 * 60),
        "normal" => (100, 30 * 60),
        "load" => (250, 30 * 60),
        "stress" => (500, 60 * 60),
        "capacity" => (1000, 60 * 60),
        "soak" => (0, 24 * 3600),
        _ => return None,
    })
}

enum Phase<G: Game> {
    Waiting { start_at_ms: u64 },
    Queue(Box<LobbyClient<QuicClient>>),
    Play(Box<NetClient<G, QuicClient>>),
    Failed,
}

struct Bot<G: Game> {
    id: u64,
    phase: Phase<G>,
    queued_at_ms: u64,
    match_wait_ms: Option<u64>,
}

/// Values read from a bot at the end.
#[derive(Copy, Clone, Debug, Default)]
struct BotResult {
    played: bool,
    desyncs: u32,
    checksums_ok: u32,
    rtt_ms: f32,
    stalls: u32,
    reconnects: u32,
    syncs: u32,
    sent: u64,
    lost: u64,
    match_wait_ms: u64,
}

#[derive(Default)]
struct Live {
    queued: AtomicU64,
    playing: AtomicU64,
    failed: AtomicU64,
    desyncs: AtomicU64,
}

/// A sample taken from the server status page.
#[derive(Copy, Clone, Debug, Default)]
struct ServerSample {
    t: f64,
    cpu: Option<f64>,
    mem: Option<f64>,
    rss: Option<f64>,
    p99: Option<f64>,
    max: Option<f64>,
    overruns: f64,
    ticks: f64,
    desync_reports: f64,
    players: f64,
}

fn parse_sample(t: f64, json: &str) -> ServerSample {
    ServerSample {
        t,
        cpu: json_number(json, "cpu_pct"),
        mem: json_number(json, "mem_pct"),
        rss: json_number(json, "rss_mb"),
        p99: json_number(json, "tick_p99_us"),
        max: json_number(json, "tick_max_us"),
        overruns: json_number(json, "tick_overruns").unwrap_or(0.0),
        ticks: json_number(json, "ticks").unwrap_or(0.0),
        desync_reports: json_number(json, "desync_reports").unwrap_or(0.0),
        players: json_number(json, "players").unwrap_or(0.0),
    }
}

/// Least-squares slope (y units / second).
fn slope(points: &[(f64, f64)]) -> Option<f64> {
    if points.len() < 3 {
        return None;
    }
    let n = points.len() as f64;
    let (sx, sy) = points.iter().fold((0.0, 0.0), |a, p| (a.0 + p.0, a.1 + p.1));
    let (mx, my) = (sx / n, sy / n);
    let (num, den) = points.iter().fold((0.0, 0.0), |a, p| (a.0 + (p.0 - mx) * (p.1 - my), a.1 + (p.0 - mx).powi(2)));
    (den > 0.0).then(|| num / den)
}

fn finish<G: Game>(bot: &mut Bot<G>) -> BotResult {
    let mut r = BotResult { match_wait_ms: bot.match_wait_ms.unwrap_or(0), ..BotResult::default() };
    if let Phase::Play(client) = &mut bot.phase {
        let n = client.stats();
        r.played = client.session().is_some();
        r.desyncs = n.desyncs;
        r.checksums_ok = n.checksums_ok;
        r.rtt_ms = n.rtt_ms;
        r.stalls = n.stalls;
        r.reconnects = n.reconnects;
        r.syncs = n.syncs;
        if let Some((sent, lost)) = client.transport().path_stats() {
            r.sent = sent;
            r.lost = lost;
        }
        client.disconnect();
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn worker<G: Game + Send>(
    mut bots: Vec<Bot<G>>,
    lobby: SocketAddr,
    certificate: Arc<Vec<u8>>,
    bot_input: BotInput<G>,
    seconds: u64,
    started: Instant,
    live: Arc<Live>,
    stop: Arc<AtomicBool>,
) -> Vec<BotResult> {
    let frame = Duration::from_micros(16_667);
    let mut next = Instant::now();
    loop {
        let now = started.elapsed().as_millis() as u64;
        if now >= seconds * 1000 || stop.load(Ordering::Relaxed) {
            break;
        }
        for bot in bots.iter_mut() {
            let mut next_phase = None;
            match &mut bot.phase {
                Phase::Waiting { start_at_ms } => {
                    if now >= *start_at_ms {
                        match LobbyClient::quic(lobby, &certificate, &guest_credential(bot.id), sim_platform::InputKind::KeyboardMouse) {
                            Ok(c) => {
                                live.queued.fetch_add(1, Ordering::Relaxed);
                                bot.queued_at_ms = now;
                                next_phase = Some(Phase::Queue(Box::new(c)));
                            }
                            Err(_) => {
                                live.failed.fetch_add(1, Ordering::Relaxed);
                                next_phase = Some(Phase::Failed);
                            }
                        }
                    }
                }
                Phase::Queue(c) => match c.poll(now) {
                    LobbyStatus::Assigned(a) => {
                        live.queued.fetch_sub(1, Ordering::Relaxed);
                        match QuicClient::connect(a.addr, &certificate) {
                            Ok(t) => {
                                bot.match_wait_ms = Some(now - bot.queued_at_ms);
                                live.playing.fetch_add(1, Ordering::Relaxed);
                                let config = ClientConfig { ticket: Some(a.ticket), ..ClientConfig::default() };
                                next_phase = Some(Phase::Play(Box::new(NetClient::new(t, sim_quic::Server, config))));
                            }
                            Err(_) => {
                                live.failed.fetch_add(1, Ordering::Relaxed);
                                next_phase = Some(Phase::Failed);
                            }
                        }
                    }
                    LobbyStatus::Rejected(_) => {
                        live.queued.fetch_sub(1, Ordering::Relaxed);
                        live.failed.fetch_add(1, Ordering::Relaxed);
                        next_phase = Some(Phase::Failed);
                    }
                    _ => {}
                },
                Phase::Play(client) => {
                    let slot = client.slot().unwrap_or(0) as u32;
                    let seed = bot.id as u32;
                    let before = client.stats().desyncs;
                    client.update(now, &mut |tick| bot_input(seed, slot, tick));
                    let after = client.stats().desyncs;
                    if after > before {
                        live.desyncs.fetch_add((after - before) as u64, Ordering::Relaxed);
                    }
                    if let ClientState::Rejected(_) = client.state() {
                        live.playing.fetch_sub(1, Ordering::Relaxed);
                        live.failed.fetch_add(1, Ordering::Relaxed);
                        next_phase = Some(Phase::Failed);
                    }
                }
                Phase::Failed => {}
            }
            if let Some(p) = next_phase {
                bot.phase = p;
            }
        }
        // ~60 Hz frame loop like a real client; if behind, continue without sleeping.
        next += frame;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    bots.iter_mut().map(finish).collect()
}

struct Check {
    name: &'static str,
    target: String,
    measured: String,
    pass: Option<bool>,
}

/// Entry point of the load test binary.
pub fn main<G: Game + Send>(bot_input: BotInput<G>) -> std::io::Result<()>
where
    NetClient<G, QuicClient>: Send,
{
    let profile_name: String = arg("--profile", String::from("basic"));
    let Some((profile_bots, profile_seconds)) = profile(&profile_name) else {
        eprintln!("unknown profile: {profile_name} (basic|normal|load|stress|capacity|soak)");
        std::process::exit(2);
    };
    let bots: usize = arg("--bots", profile_bots);
    if bots == 0 {
        eprintln!("the soak profile requires --bots <measured safe capacity>");
        std::process::exit(2);
    }
    let seconds: u64 = arg("--seconds", profile_seconds);
    let ramp: u64 = arg("--ramp-seconds", (bots as u64 / 10).clamp(5, 120));
    let threads: usize = arg("--threads", std::thread::available_parallelism().map_or(4, |n| n.get())).max(1);
    // The status port is not publicly exposed; read it from the load test machine via an SSH tunnel:
    //   ssh -N -L 8090:127.0.0.1:8090 user@<server>
    let (lobby_port, status_port) = default_ports(G::NAME);
    let lobby_text: String = arg("--lobby", format!("{DEFAULT_HOST}:{lobby_port}"));
    let default_status = format!("http://127.0.0.1:{status_port}/status");
    let status_url: String = arg("--status", if has_arg("--no-status") { String::new() } else { default_status });
    let report_path: String = arg("--report", String::new());
    let id_base: u64 = arg("--id-base", 1_000_000);
    let cert_path: String = arg("--cert", String::new());
    if cert_path.is_empty() {
        eprintln!("--cert <server certificate (.der)> is required");
        std::process::exit(2);
    }
    let certificate = Arc::new(std::fs::read(&cert_path)?);
    let Some(lobby) = lobby_text.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
        eprintln!("could not resolve lobby address: {lobby_text}");
        std::process::exit(2);
    };
    println!(
        "{} load test: {bots} bots, {seconds} s ({profile_name}), ramping over {ramp} s, {threads} threads; lobby {lobby_text} ({lobby})",
        G::NAME
    );

    let started = Instant::now();
    let live = Arc::new(Live::default());
    let stop = Arc::new(AtomicBool::new(false));

    // Server samples.
    let samples: Arc<Mutex<Vec<ServerSample>>> = Arc::new(Mutex::new(Vec::new()));
    let sampler = if status_url.is_empty() {
        None
    } else {
        let (samples, stop, url) = (samples.clone(), stop.clone(), status_url.clone());
        Some(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Some(json) = fetch(&url) {
                    samples.lock().unwrap().push(parse_sample(started.elapsed().as_secs_f64(), &json));
                }
                for _ in 0..50 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }))
    };

    // Bots are spread across threads; their start times are spread over the ramp.
    let mut groups: Vec<Vec<Bot<G>>> = (0..threads).map(|_| Vec::new()).collect();
    for i in 0..bots {
        let start_at_ms = ramp * 1000 * i as u64 / bots as u64;
        groups[i % threads].push(Bot { id: id_base + i as u64, phase: Phase::Waiting { start_at_ms }, queued_at_ms: 0, match_wait_ms: None });
    }
    let handles: Vec<_> = groups
        .into_iter()
        .map(|g| {
            let (cert, live, stop) = (certificate.clone(), live.clone(), stop.clone());
            std::thread::spawn(move || worker::<G>(g, lobby, cert, bot_input, seconds, started, live, stop))
        })
        .collect();

    // Progress.
    let mut last = 0;
    while started.elapsed().as_secs() < seconds && !handles.iter().all(|h| h.is_finished()) {
        std::thread::sleep(Duration::from_millis(500));
        let t = started.elapsed().as_secs();
        if t / 10 != last {
            last = t / 10;
            let s = samples.lock().unwrap().last().copied();
            println!(
                "t={t:>5}s queued={} playing={} failed={} desyncs={}{}",
                live.queued.load(Ordering::Relaxed),
                live.playing.load(Ordering::Relaxed),
                live.failed.load(Ordering::Relaxed),
                live.desyncs.load(Ordering::Relaxed),
                s.map_or(String::new(), |s| format!(
                    " | server: players={} cpu={} ram={} tick p99={}",
                    s.players,
                    s.cpu.map_or("-".into(), |v| format!("{v:.0}%")),
                    s.mem.map_or("-".into(), |v| format!("{v:.0}%")),
                    s.p99.map_or("-".into(), |v| format!("{:.2}ms", v / 1000.0)),
                ))
            );
        }
    }
    let results: Vec<BotResult> = handles.into_iter().flat_map(|h| h.join().expect("bot thread panicked")).collect();
    stop.store(true, Ordering::Relaxed);
    if let Some(s) = sampler {
        let _ = s.join();
    }

    // Summary.
    let played: Vec<&BotResult> = results.iter().filter(|r| r.played).collect();
    let desyncs: u64 = results.iter().map(|r| r.desyncs as u64).sum();
    let checksums: u64 = results.iter().map(|r| r.checksums_ok as u64).sum();
    let (sent, lost) = results.iter().fold((0u64, 0u64), |a, r| (a.0 + r.sent, a.1 + r.lost));
    let loss_pct = if sent > 0 { lost as f64 / sent as f64 * 100.0 } else { 0.0 };
    let mut rtts: Vec<f32> = played.iter().map(|r| r.rtt_ms).collect();
    rtts.sort_by(|a, b| a.total_cmp(b));
    let pct = |v: &[f32], p: f64| v.get(((v.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0.0);
    let mut waits: Vec<f32> = played.iter().map(|r| r.match_wait_ms as f32).collect();
    waits.sort_by(|a, b| a.total_cmp(b));
    println!(
        "\nbots: {} / {bots} joined a match, {} failed; checksums verified {checksums}, desyncs {desyncs}; stalls {}, reconnects {}, state downloads {}",
        played.len(),
        live.failed.load(Ordering::Relaxed),
        results.iter().map(|r| r.stalls as u64).sum::<u64>(),
        results.iter().map(|r| r.reconnects as u64).sum::<u64>(),
        results.iter().map(|r| r.syncs as u64).sum::<u64>(),
    );
    println!(
        "rtt p50 {:.0} ms, p99 {:.0} ms; match wait p50 {:.1} s; QUIC packet loss {loss_pct:.3}% ({lost}/{sent})",
        pct(&rtts, 0.5),
        pct(&rtts, 0.99),
        pct(&waits, 0.5) / 1000.0
    );

    // Only samples taken after the ramp are evaluated.
    let steady: Vec<ServerSample> = samples.lock().unwrap().iter().copied().filter(|s| s.t >= ramp as f64 + 10.0).collect();
    let max_of = |f: &dyn Fn(&ServerSample) -> Option<f64>| steady.iter().filter_map(f).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))));
    let cpu = max_of(&|s| s.cpu);
    let mem = max_of(&|s| s.mem);
    let p99 = max_of(&|s| s.p99);
    let tick_max = max_of(&|s| s.max);
    let overruns: f64 = steady.iter().map(|s| s.overruns).sum();
    let ticks: f64 = steady.iter().map(|s| s.ticks).sum();
    let server_desyncs = steady.last().map_or(0.0, |s| s.desync_reports);
    let rss: Vec<(f64, f64)> = steady.iter().filter_map(|s| s.rss.map(|r| (s.t, r))).collect();
    let growth = slope(&rss).map(|per_s| {
        let mean = rss.iter().map(|p| p.1).sum::<f64>() / rss.len() as f64;
        per_s * 3600.0 / mean.max(1.0) * 100.0
    });
    let no_server = steady.is_empty();
    let fmt = |v: Option<f64>, f: &dyn Fn(f64) -> String| v.map_or("not measured".to_string(), f);
    let checks = vec![
        Check { name: "CPU usage", target: format!("< {TARGET_CPU_PCT:.0}%"), measured: fmt(cpu, &|v| format!("max {v:.1}%")), pass: cpu.map(|v| v < TARGET_CPU_PCT) },
        Check { name: "RAM usage", target: format!("< {TARGET_MEM_PCT:.0}%"), measured: fmt(mem, &|v| format!("max {v:.1}%")), pass: mem.map(|v| v < TARGET_MEM_PCT) },
        Check { name: "Tick P99", target: "< 8 ms".into(), measured: fmt(p99, &|v| format!("worst window {:.2} ms", v / 1000.0)), pass: p99.map(|v| v < TARGET_TICK_P99_US) },
        Check {
            name: "Tick deadline (16.67 ms)",
            target: "never exceeded".into(),
            measured: if no_server { "not measured".into() } else { format!("{overruns:.0} / {ticks:.0} ticks over; longest {}", fmt(tick_max, &|v| format!("{:.2} ms", v / 1000.0))) },
            pass: (!no_server).then_some(overruns == 0.0),
        },
        Check { name: "Packet loss", target: format!("< {TARGET_LOSS_PCT:.0}%"), measured: format!("{loss_pct:.3}%"), pass: (sent > 0).then_some(loss_pct < TARGET_LOSS_PCT) },
        Check {
            name: "Deterministic desync",
            target: "0".into(),
            measured: format!("client {desyncs}, reported to server {server_desyncs:.0}"),
            pass: Some(desyncs == 0 && server_desyncs == 0.0 && checksums > 0),
        },
        Check {
            name: "Steadily growing RAM",
            target: format!("< {TARGET_RAM_GROWTH_PCT_PER_HOUR:.0}%/hour"),
            measured: fmt(growth, &|v| format!("{v:.2}%/hour")),
            pass: growth.map(|v| v < TARGET_RAM_GROWTH_PCT_PER_HOUR),
        },
        Check {
            name: "All bots joined a match",
            target: format!("{bots}"),
            measured: format!("{}", played.len()),
            pass: Some(played.len() == bots),
        },
    ];
    println!("\n{:<26} {:<14} {:<44} result", "target", "threshold", "measured");
    for c in &checks {
        let verdict = match c.pass {
            Some(true) => "PASS",
            Some(false) => "FAIL",
            None => "not measured",
        };
        println!("{:<26} {:<14} {:<44} {verdict}", c.name, c.target, c.measured);
    }
    if no_server {
        println!("\n(no server measurements: start the server with --status-port and pass the --status URL)");
    }

    if !report_path.is_empty() {
        let items: Vec<String> = checks
            .iter()
            .map(|c| {
                format!(
                    "{{\"name\":\"{}\",\"target\":\"{}\",\"measured\":\"{}\",\"pass\":{}}}",
                    c.name,
                    c.target,
                    c.measured,
                    c.pass.map_or("null".to_string(), |p| p.to_string())
                )
            })
            .collect();
        let json = format!(
            "{{\"game\":\"{}\",\"profile\":\"{profile_name}\",\"bots\":{bots},\"seconds\":{seconds},\"played\":{},\"loss_pct\":{loss_pct:.4},\"desyncs\":{desyncs},\"checks\":[{}]}}\n",
            G::NAME,
            played.len(),
            items.join(",")
        );
        std::fs::write(&report_path, json)?;
        println!("report: {report_path}");
    }
    let all_pass = checks.iter().all(|c| c.pass != Some(false));
    if !all_pass {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_match_the_test_plan() {
        assert_eq!(profile("basic"), Some((50, 900)));
        assert_eq!(profile("normal"), Some((100, 1800)));
        assert_eq!(profile("load"), Some((250, 1800)));
        assert_eq!(profile("stress"), Some((500, 3600)));
        assert_eq!(profile("capacity"), Some((1000, 3600)));
        assert_eq!(profile("soak"), Some((0, 86_400)));
        assert_eq!(profile("x"), None);
    }

    #[test]
    fn ram_slope() {
        let flat: Vec<(f64, f64)> = (0..10).map(|i| (i as f64 * 5.0, 100.0)).collect();
        assert_eq!(slope(&flat), Some(0.0));
        let growing: Vec<(f64, f64)> = (0..10).map(|i| (i as f64, 100.0 + i as f64)).collect();
        assert!((slope(&growing).unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(slope(&flat[..2]), None);
    }
}

/// Guest account proof for a bot: the key is derived from the id, so the same bot is the same
/// account on every run (the server creates it if missing). Not secret; for load testing only.
/// Derived with a different prefix than the `<game>-bot` key, so the two tools do not collide on
/// the same server.
fn guest_credential(id: u64) -> Vec<u8> {
    let mut secret = [0xB7u8; 32];
    secret[..8].copy_from_slice(&id.to_le_bytes());
    let mut credential = b"guest".to_vec();
    credential.extend_from_slice(&secret);
    credential
}
