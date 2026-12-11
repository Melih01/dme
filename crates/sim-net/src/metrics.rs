//! Server process metrics: tick duration distribution, open match/player counts, network
//! counters, and CPU/RAM usage read from the operating system.
//!
//! All match threads write to a single process-wide registry (`global()`); the sampler
//! (`Sampler`) computes windowed values at intervals. Status pages and load tests read these
//! samples. The registry is lock-free (atomic counters), so it does not slow the tick loop.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Duration of one tick at 60 Hz (microseconds): a tick that exceeds this did not finish on time.
pub const TICK_DEADLINE_US: u64 = 16_667;
const BUCKET_US: u64 = 25;
const BUCKETS: usize = 2000; // 0..50 ms; anything above goes into the last bucket

/// Lock-free tick duration histogram.
pub struct TickHistogram {
    buckets: Vec<AtomicU64>,
    max_us: AtomicU64,
}

impl Default for TickHistogram {
    fn default() -> Self {
        TickHistogram { buckets: (0..BUCKETS).map(|_| AtomicU64::new(0)).collect(), max_us: AtomicU64::new(0) }
    }
}

impl TickHistogram {
    pub fn record(&self, us: u64) {
        let i = ((us / BUCKET_US) as usize).min(BUCKETS - 1);
        self.buckets[i].fetch_add(1, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    pub fn counts(&self) -> Vec<u64> {
        self.buckets.iter().map(|b| b.load(Ordering::Relaxed)).collect()
    }

    /// Reads and resets the longest tick so far (for a per-window maximum).
    pub fn take_max(&self) -> u64 {
        self.max_us.swap(0, Ordering::Relaxed)
    }
}

/// Percentile from bucket counts (microseconds, the bucket's upper bound).
pub fn percentile(counts: &[u64], p: f64) -> u64 {
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return 0;
    }
    let want = ((total as f64) * p).ceil().max(1.0) as u64;
    let mut seen = 0;
    for (i, c) in counts.iter().enumerate() {
        seen += c;
        if seen >= want {
            return (i as u64 + 1) * BUCKET_US;
        }
    }
    counts.len() as u64 * BUCKET_US
}

/// Process-wide counters. Match threads add deltas.
#[derive(Default)]
pub struct ServerMetrics {
    pub ticks: TickHistogram,
    pub matches: AtomicI64,
    pub players: AtomicI64,
    pub matches_finished: AtomicU64,
    pub packets_in: AtomicU64,
    pub packets_bad: AtomicU64,
    pub rate_limited: AtomicU64,
    pub inputs_invalid: AtomicU64,
    pub missed_inputs: AtomicU64,
    pub desync_reports: AtomicU64,
    pub auth_rejected: AtomicU64,
}

pub fn global() -> &'static ServerMetrics {
    static METRICS: OnceLock<ServerMetrics> = OnceLock::new();
    METRICS.get_or_init(ServerMetrics::default)
}

/// The last values a match thread wrote to the registry; only differences are added.
#[derive(Default)]
pub struct MatchMeter {
    players: i64,
    packets_in: u64,
    packets_bad: u64,
    rate_limited: u64,
    inputs_invalid: u64,
    missed_inputs: u64,
    desync_reports: u64,
    auth_rejected: u64,
    /// This match's own tick durations (for the report).
    pub local: Vec<u64>,
}

impl MatchMeter {
    pub fn start() -> Self {
        // Built in place: `..MatchMeter::default()` would create (and drop) a temporary meter,
        // whose `Drop` counted a finished match and undid the `matches` increment below.
        let mut meter = MatchMeter::default();
        meter.local = vec![0; BUCKETS];
        global().matches.fetch_add(1, Ordering::Relaxed);
        meter
    }

    pub fn tick(&mut self, us: u64) {
        global().ticks.record(us);
        let i = ((us / BUCKET_US) as usize).min(BUCKETS - 1);
        self.local[i] += 1;
    }

    pub fn update(&mut self, players: usize, stats: &crate::server::ServerStats, missed_inputs: u64) {
        let g = global();
        let players = players as i64;
        g.players.fetch_add(players - self.players, Ordering::Relaxed);
        self.players = players;
        let add = |counter: &AtomicU64, last: &mut u64, now: u64| {
            counter.fetch_add(now.saturating_sub(*last), Ordering::Relaxed);
            *last = now;
        };
        add(&g.packets_in, &mut self.packets_in, stats.packets_in);
        add(&g.packets_bad, &mut self.packets_bad, stats.packets_bad);
        add(&g.rate_limited, &mut self.rate_limited, stats.rate_limited);
        add(&g.inputs_invalid, &mut self.inputs_invalid, stats.inputs_invalid);
        add(&g.missed_inputs, &mut self.missed_inputs, missed_inputs);
        add(&g.desync_reports, &mut self.desync_reports, stats.desync_reports as u64);
        add(&g.auth_rejected, &mut self.auth_rejected, stats.auth_rejected as u64);
    }

    /// Tick duration percentile for this match (microseconds).
    pub fn percentile(&self, p: f64) -> u64 {
        percentile(&self.local, p)
    }
}

impl Drop for MatchMeter {
    fn drop(&mut self) {
        let g = global();
        g.matches.fetch_sub(1, Ordering::Relaxed);
        g.players.fetch_sub(self.players, Ordering::Relaxed);
        g.matches_finished.fetch_add(1, Ordering::Relaxed);
    }
}

/// Resource usage read from the operating system. Only populated on Linux.
#[derive(Copy, Clone, Debug, Default)]
pub struct ProcessUsage {
    /// Total CPU time of the process (seconds).
    pub cpu_seconds: f64,
    /// Resident memory of the process (RSS), in bytes.
    pub rss_bytes: u64,
    pub mem_total_bytes: u64,
    pub mem_available_bytes: u64,
}

impl ProcessUsage {
    pub fn read() -> Option<ProcessUsage> {
        #[cfg(target_os = "linux")]
        {
            let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
            // The command name is in parentheses and may contain spaces; fields are counted after it.
            let rest = &stat[stat.rfind(')')? + 2..];
            let fields: Vec<&str> = rest.split_whitespace().collect();
            // utime and stime: fields 14 and 15 (11 and 12 within `rest`). Clock tick is 100 Hz.
            let clk = 100.0;
            let cpu = (fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?) / clk;
            let kb = |text: &str, key: &str| -> Option<u64> {
                let line = text.lines().find(|l| l.starts_with(key))?;
                line.split_whitespace().nth(1)?.parse::<u64>().ok().map(|v| v * 1024)
            };
            let status = std::fs::read_to_string("/proc/self/status").ok()?;
            let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
            Some(ProcessUsage {
                cpu_seconds: cpu,
                rss_bytes: kb(&status, "VmRSS:")?,
                mem_total_bytes: kb(&meminfo, "MemTotal:")?,
                mem_available_bytes: kb(&meminfo, "MemAvailable:")?,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

/// Summary of one sampling window.
#[derive(Copy, Clone, Debug, Default)]
pub struct Sample {
    pub uptime_s: f64,
    pub matches: i64,
    pub players: i64,
    pub matches_finished: u64,
    /// Tick count in the window and duration percentiles (microseconds).
    pub ticks: u64,
    pub tick_p50_us: u64,
    pub tick_p99_us: u64,
    pub tick_max_us: u64,
    /// Number of ticks in the window that exceeded 16.67 ms.
    pub tick_overruns: u64,
    /// Process CPU usage as a percentage of all cores (Linux).
    pub cpu_pct: Option<f64>,
    pub rss_mb: Option<f64>,
    /// Percentage of system memory in use (Linux).
    pub mem_pct: Option<f64>,
    pub packets_in: u64,
    pub packets_bad: u64,
    pub rate_limited: u64,
    pub inputs_invalid: u64,
    pub missed_inputs: u64,
    pub desync_reports: u64,
    pub auth_rejected: u64,
}

impl Sample {
    pub fn to_json(&self) -> String {
        let opt = |v: Option<f64>| v.map_or("null".to_string(), |v| format!("{v:.2}"));
        format!(
            "{{\"uptime_s\":{:.1},\"matches\":{},\"players\":{},\"matches_finished\":{},\"ticks\":{},\"tick_p50_us\":{},\"tick_p99_us\":{},\"tick_max_us\":{},\"tick_overruns\":{},\"cpu_pct\":{},\"rss_mb\":{},\"mem_pct\":{},\"packets_in\":{},\"packets_bad\":{},\"rate_limited\":{},\"inputs_invalid\":{},\"missed_inputs\":{},\"desync_reports\":{},\"auth_rejected\":{}}}",
            self.uptime_s,
            self.matches,
            self.players,
            self.matches_finished,
            self.ticks,
            self.tick_p50_us,
            self.tick_p99_us,
            self.tick_max_us,
            self.tick_overruns,
            opt(self.cpu_pct),
            opt(self.rss_mb),
            opt(self.mem_pct),
            self.packets_in,
            self.packets_bad,
            self.rate_limited,
            self.inputs_invalid,
            self.missed_inputs,
            self.desync_reports,
            self.auth_rejected,
        )
    }
}

/// Window sampler: each `sample` call summarizes the time since the previous call.
pub struct Sampler {
    started: Instant,
    last: Instant,
    last_counts: Vec<u64>,
    last_cpu: Option<f64>,
    cores: f64,
}

impl Default for Sampler {
    fn default() -> Self {
        Sampler::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        let now = Instant::now();
        Sampler {
            started: now,
            last: now,
            last_counts: global().ticks.counts(),
            last_cpu: ProcessUsage::read().map(|u| u.cpu_seconds),
            cores: std::thread::available_parallelism().map_or(1, |n| n.get()) as f64,
        }
    }

    pub fn sample(&mut self) -> Sample {
        let g = global();
        let now = Instant::now();
        let wall = now.duration_since(self.last).as_secs_f64().max(1e-6);
        self.last = now;
        let counts = g.ticks.counts();
        let window: Vec<u64> = counts.iter().zip(&self.last_counts).map(|(a, b)| a - b).collect();
        self.last_counts = counts;
        let deadline_bucket = (TICK_DEADLINE_US / BUCKET_US) as usize;
        let usage = ProcessUsage::read();
        let cpu_pct = usage.and_then(|u| {
            let prev = self.last_cpu.replace(u.cpu_seconds)?;
            Some((u.cpu_seconds - prev) / wall / self.cores * 100.0)
        });
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Sample {
            uptime_s: now.duration_since(self.started).as_secs_f64(),
            matches: g.matches.load(Ordering::Relaxed),
            players: g.players.load(Ordering::Relaxed),
            matches_finished: load(&g.matches_finished),
            ticks: window.iter().sum(),
            tick_p50_us: percentile(&window, 0.50),
            tick_p99_us: percentile(&window, 0.99),
            tick_max_us: g.ticks.take_max(),
            tick_overruns: window[deadline_bucket.min(window.len())..].iter().sum(),
            cpu_pct,
            rss_mb: usage.map(|u| u.rss_bytes as f64 / 1_048_576.0),
            mem_pct: usage.map(|u| {
                (u.mem_total_bytes.saturating_sub(u.mem_available_bytes)) as f64 / u.mem_total_bytes.max(1) as f64 * 100.0
            }),
            packets_in: load(&g.packets_in),
            packets_bad: load(&g.packets_bad),
            rate_limited: load(&g.rate_limited),
            inputs_invalid: load(&g.inputs_invalid),
            missed_inputs: load(&g.missed_inputs),
            desync_reports: load(&g.desync_reports),
            auth_rejected: load(&g.auth_rejected),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_matches_are_counted() {
        // The registry is process-wide: other tests may run matches meanwhile, so only this
        // meter's own effect is checked, with the counters read before and after.
        let g = global();
        let (m0, f0) = (g.matches.load(Ordering::Relaxed), g.matches_finished.load(Ordering::Relaxed));
        let meter = MatchMeter::start();
        assert!(g.matches.load(Ordering::Relaxed) >= m0 + 1, "a running match is counted");
        assert_eq!(g.matches_finished.load(Ordering::Relaxed), f0, "starting is not finishing");
        drop(meter);
        assert!(g.matches_finished.load(Ordering::Relaxed) >= f0 + 1);
    }

    #[test]
    fn percentiles_from_buckets() {
        let h = TickHistogram::default();
        for us in 0..100u64 {
            h.record(100 + us * 10); // 100..1090 µs
        }
        let c = h.counts();
        assert_eq!(c.iter().sum::<u64>(), 100);
        let p50 = percentile(&c, 0.5);
        let p99 = percentile(&c, 0.99);
        assert!((575..=625).contains(&p50), "{p50}");
        assert!((1075..=1100).contains(&p99), "{p99}");
        assert_eq!(percentile(&[0; 4], 0.99), 0);
        h.record(10_000_000);
        assert_eq!(h.take_max(), 10_000_000);
        assert_eq!(h.take_max(), 0);
    }
}
