//! Hosting multiple matches in one process: each match runs on its own thread and its own
//! port (plain UDP or another supplied transport).
//!
//! A single match's simulation is single-threaded (determinism requires it); the server
//! scales across cores by running matches independently of each other.

use crate::auth::MatchResult;
use crate::metrics::MatchMeter;
use crate::server::{NetServer, ServerConfig, ServerStats};
use crate::transport::{Transport, UdpTransport};
use sim_core::Game;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Summary of a finished match.
#[derive(Clone, Debug)]
pub struct MatchReport {
    pub ticks: u32,
    pub final_hash: u128,
    pub missed_inputs: u64,
    pub stats: ServerStats,
    /// The match's encoded replay (decode with `sim_rollback::Replay::decode`).
    pub replay: Vec<u8>,
    /// Tick duration percentiles for this match (microseconds).
    pub tick_p99_us: u64,
    pub tick_max_us: u64,
    /// Result read from the server's own simulation (if the game reports one).
    pub result: Option<MatchResult>,
    /// JSON record of the result signed with the match key (in ticketed matches); sent to the backend.
    pub result_json: Option<String>,
}

/// Grace period after the game reports its result, so clients can receive the final frames.
const RESULT_GRACE_MS: u64 = 3000;

/// A running match.
pub struct MatchHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<MatchReport>,
}

impl MatchHandle {
    /// Address clients connect to.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Stops the match and waits for its summary.
    pub fn stop(self) -> MatchReport {
        self.stop.store(true, Ordering::Relaxed);
        self.wait()
    }

    /// Waits until the match ends on its own.
    pub fn wait(self) -> MatchReport {
        self.thread.join().expect("match thread panicked")
    }
}

#[derive(Copy, Clone, Debug)]
pub struct MatchLimits {
    /// Maximum match duration; 0 means unlimited.
    pub max_seconds: u64,
    /// After the match starts, it closes if nobody stays connected for this long.
    pub empty_timeout_ms: u64,
    /// The match closes if it does not start (slots are not filled) within this time; 0 means unlimited.
    pub start_timeout_ms: u64,
}

impl Default for MatchLimits {
    fn default() -> Self {
        MatchLimits { max_seconds: 0, empty_timeout_ms: 10_000, start_timeout_ms: 60_000 }
    }
}

/// Starts a new match on `bind` (on an OS-chosen port if the port is 0).
pub fn spawn_match<G: Game>(
    bind: SocketAddr,
    config: ServerConfig,
    limits: MatchLimits,
) -> std::io::Result<MatchHandle>
where
    NetServer<G, UdpTransport>: Send,
{
    let transport = UdpTransport::bind(bind)?;
    let addr = transport.local_addr()?;
    spawn_match_on::<G, _>(transport, addr, config, limits)
}

/// Starts a new match on an existing transport (e.g. encrypted QUIC). `addr` is the address
/// the transport listens on.
pub fn spawn_match_on<G: Game, T: Transport + Send + 'static>(
    transport: T,
    addr: SocketAddr,
    config: ServerConfig,
    limits: MatchLimits,
) -> std::io::Result<MatchHandle>
where
    NetServer<G, T>: Send,
{
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new().name(format!("match-{}", addr.port())).spawn(move || {
        let mut server: NetServer<G, T> = NetServer::new(transport, config);
        let start = Instant::now();
        let mut empty_since: Option<u64> = None;
        let mut ended_at: Option<u64> = None;
        let mut meter = MatchMeter::start();
        let mut tick_max_us = 0;
        let mut last_meter_ms = 0;
        loop {
            let now = start.elapsed().as_millis() as u64;
            let unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            server.set_wall_clock(unix);
            // Tick duration: the update's duration divided by the number of ticks advanced.
            let before = server.session().tick();
            let t0 = Instant::now();
            server.update(now);
            let advanced = server.session().tick() - before;
            if advanced > 0 {
                let us = t0.elapsed().as_micros() as u64 / advanced as u64;
                tick_max_us = tick_max_us.max(us);
                for _ in 0..advanced {
                    meter.tick(us);
                }
            }
            if now - last_meter_ms >= 250 {
                last_meter_ms = now;
                meter.update(server.connected_players(), &server.stats(), server.session().missed_inputs());
            }
            // If the game has reported its result, the match closes shortly after.
            if server.session().outcome().is_some() {
                let at = *ended_at.get_or_insert(now);
                if now - at >= RESULT_GRACE_MS {
                    break;
                }
            }

            if flag.load(Ordering::Relaxed) {
                break;
            }
            if limits.max_seconds > 0 && now >= limits.max_seconds * 1000 {
                break;
            }
            if server.started() {
                if server.connected_players() == 0 {
                    let since = *empty_since.get_or_insert(now);
                    if now - since >= limits.empty_timeout_ms {
                        break;
                    }
                } else {
                    empty_since = None;
                }
            } else if limits.start_timeout_ms > 0 && now >= limits.start_timeout_ms {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        meter.update(server.connected_players(), &server.stats(), server.session().missed_inputs());
        // Time is up or the match was stopped: if the game reported no result, the current scores are used.
        if server.started() {
            server.session_mut().finish_time_up();
        }
        let match_id = config.auth.map_or(0, |a| a.match_id);
        let result = server.match_result(match_id);
        let result_json = match (&result, config.auth) {
            (Some(r), Some(auth)) => Some(r.to_json(&auth.key)),
            _ => None,
        };
        let s = server.session();
        MatchReport {
            ticks: s.tick(),
            final_hash: s.sim().hash(),
            missed_inputs: s.missed_inputs(),
            stats: server.stats(),
            replay: s.replay().encode(),
            tick_p99_us: meter.percentile(0.99),
            tick_max_us,
            result,
            result_json,
        }
    })?;
    Ok(MatchHandle { addr, stop, thread })
}
