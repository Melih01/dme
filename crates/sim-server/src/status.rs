//! Status page and metrics log.
//!
//! `--status-port 8080`: the process answers `GET /status` (and any path) with the latest sample as
//! JSON. It can be exposed publicly behind a reverse proxy; the load test also reads resource usage
//! from here. Read-only: it never changes anything.
//!
//! A lobby also answers `GET /online` with the players online right now (`{"online":[{"id",
//! "name","state"}]}`, state `menu`, `room`, `queue` or `match`). That names players: a public
//! reverse proxy must pass only `/status` (rewrite every path to it).
//!
//! `--metrics-log file`: each sample is appended as one JSON line (for analyzing long runs).

use sim_net::metrics::{Sample, Sampler};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Sampling interval.
pub const SAMPLE_SECONDS: u64 = 5;

/// Match hosts registered with this lobby (a JSON array), shown as `hosts` on the status page.
static HOSTS: Mutex<Option<String>> = Mutex::new(None);

/// Sets the `hosts` field of the status page (lobby with a cluster).
pub fn set_hosts(json: String) {
    *HOSTS.lock().unwrap() = Some(json);
}

/// Players online in this lobby (a JSON array), served at `/online`.
static ONLINE: Mutex<Option<String>> = Mutex::new(None);

/// Sets the list served at `/online` (lobby).
pub fn set_online(players: &[sim_platform::social::OnlinePlayer]) {
    let items: Vec<String> = players
        .iter()
        .map(|p| format!("{{\"id\":{},\"name\":{},\"state\":\"{}\"}}", p.id, json_string(&p.name), p.state.as_str()))
        .collect();
    *ONLINE.lock().unwrap() = Some(format!("[{}]", items.join(",")));
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The body of a request for `path`: `/online` gives the online players, anything else the sample.
fn body_for(path: &str, sample: &Sample) -> String {
    if path == "/online" {
        let list = ONLINE.lock().unwrap().clone().unwrap_or_else(|| "[]".into());
        return format!("{{\"online\":{list}}}");
    }
    status_json(sample)
}

/// The latest sample as JSON, with the match hosts when there are any.
fn status_json(sample: &Sample) -> String {
    let body = sample.to_json();
    match HOSTS.lock().unwrap().as_ref() {
        Some(hosts) => match body.strip_suffix('}') {
            Some(head) => format!("{head},\"hosts\":{hosts}}}"),
            None => body,
        },
        None => body,
    }
}

/// Starts the sampler and (if requested) the status server. The returned shared value is the latest sample.
pub fn start(status_port: u16, metrics_log: &str) -> std::io::Result<Arc<Mutex<Sample>>> {
    let latest = Arc::new(Mutex::new(Sample::default()));
    let mut log = if metrics_log.is_empty() {
        None
    } else {
        Some(std::fs::OpenOptions::new().create(true).append(true).open(metrics_log)?)
    };
    let shared = latest.clone();
    std::thread::Builder::new().name("metrics".into()).spawn(move || {
        let mut sampler = Sampler::new();
        loop {
            std::thread::sleep(Duration::from_secs(SAMPLE_SECONDS));
            let sample = sampler.sample();
            if let Some(f) = log.as_mut() {
                let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let line = sample.to_json().replacen('{', &format!("{{\"unix\":{unix},"), 1);
                let _ = writeln!(f, "{line}");
            }
            *shared.lock().unwrap() = sample;
        }
    })?;
    if status_port != 0 {
        let listener = TcpListener::bind(("0.0.0.0", status_port))?;
        println!("status page: http://0.0.0.0:{status_port}/status");
        let shared = latest.clone();
        std::thread::Builder::new().name("status".into()).spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                // The request content is irrelevant; only part of the header is read and discarded.
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                let path = head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/");
                let body = body_for(path, &shared.lock().unwrap());
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        })?;
    }
    Ok(latest)
}

/// Reads the status JSON from `http://host:port/path` (for the load test; plain HTTP only).
pub fn fetch(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = rest.split_once('/').map_or((rest, "/status".to_string()), |(h, p)| (h, format!("/{p}")));
    let addr = std::net::ToSocketAddrs::to_socket_addrs(&if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{hostport}:80")
    })
    .ok()?
    .next()?;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let host = hostport.split(':').next().unwrap_or(hostport);
    write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").ok()?;
    let mut text = String::new();
    stream.read_to_string(&mut text).ok()?;
    let body = text.split_once("\r\n\r\n")?.1;
    Some(body.to_string())
}

/// Reads a numeric field from a flat JSON object (dependency-free, only for this page's format).
pub fn json_number(json: &str, key: &str) -> Option<f64> {
    let at = json.find(&format!("\"{key}\":"))? + key.len() + 3;
    let tail = &json[at..];
    let end = tail.find([',', '}']).unwrap_or(tail.len());
    tail[..end].trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_numbers_from_sample_json() {
        let s = Sample { matches: 3, tick_p99_us: 812, cpu_pct: Some(41.5), ..Sample::default() };
        let j = s.to_json();
        assert_eq!(json_number(&j, "matches"), Some(3.0));
        assert_eq!(json_number(&j, "tick_p99_us"), Some(812.0));
        assert_eq!(json_number(&j, "cpu_pct"), Some(41.5));
        assert_eq!(json_number(&j, "rss_mb"), None, "empty outside Linux");
    }

    #[test]
    fn hosts_are_appended() {
        set_hosts("[{\"name\":\"m1\"}]".into());
        let j = status_json(&Sample::default());
        assert!(j.ends_with(",\"hosts\":[{\"name\":\"m1\"}]}"), "{j}");
        assert!(serde_json_like(&j));
    }

    /// Cheap well-formedness check: balanced braces and brackets.
    fn serde_json_like(j: &str) -> bool {
        j.matches('{').count() == j.matches('}').count() && j.matches('[').count() == j.matches(']').count()
    }

    #[test]
    fn online_players_are_served_only_at_their_path() {
        use sim_platform::social::{OnlinePlayer, OnlineState};
        set_online(&[
            OnlinePlayer { id: 7, name: "Ada \"A\"".into(), state: OnlineState::Match },
            OnlinePlayer { id: 9, name: "Bo".into(), state: OnlineState::Menu },
        ]);
        let online = body_for("/online", &Sample::default());
        assert!(online.starts_with("{\"online\":[{\"id\":7,\"name\":\"Ada \\\"A\\\"\",\"state\":\"match\"}"), "{online}");
        assert!(online.contains("{\"id\":9,\"name\":\"Bo\",\"state\":\"menu\"}"));
        let status = body_for("/status", &Sample::default());
        assert!(!status.contains("Bo"), "the public status must not name players");
    }
}
