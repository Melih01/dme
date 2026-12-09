//! Courier that delivers match results to the backend (`dme-api`, internal endpoint).
//!
//! The server first writes each match's signed result to disk (`--results-dir`), then the courier
//! sends it: results are not lost while the backend is down or the server restarts. An accepted (or
//! already recorded) result gets a `.posted` marker next to it; one whose signature is rejected
//! becomes `.rejected` and is never retried. On other errors the file stays in place and is retried
//! later.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// POSTs a JSON body to `http://host:port/path?query`; returns the status code and body.
/// Plain HTTP only (the internal endpoint is on 127.0.0.1).
pub fn post(url: &str, body: &str) -> Option<(u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let addr = std::net::ToSocketAddrs::to_socket_addrs(hostport).ok()?.next()?;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    // Even if the peer resets the connection (RST), the response received so far is read.
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(_) if !raw.is_empty() => break,
            Err(_) => return None,
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let status = text.split(' ').nth(1)?.parse().ok()?;
    let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_string();
    Some((status, body))
}

/// Unsent result files (oldest first).
fn pending(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter(|p| !p.with_extension("posted").exists() && !p.with_extension("rejected").exists())
        .collect();
    files.sort();
    files
}

/// Sends all pending results once; returns how many were sent.
pub fn flush(dir: &Path, url: &str) -> usize {
    let mut sent = 0;
    for file in pending(dir) {
        let Ok(body) = std::fs::read_to_string(&file) else { continue };
        match post(url, &body) {
            Some((200, reply)) => {
                std::fs::write(file.with_extension("posted"), reply).ok();
                sent += 1;
            }
            Some((403, reply)) | Some((400, reply)) => {
                eprintln!("backend rejected result {}: {reply}", file.display());
                std::fs::write(file.with_extension("rejected"), reply).ok();
            }
            // Backend down or busy: the file stays and is retried later.
            _ => break,
        }
    }
    sent
}

/// Starts the courier thread: sends pending results every 5 seconds.
pub fn start(dir: PathBuf, url: String) {
    std::thread::Builder::new()
        .name("results-courier".into())
        .spawn(move || loop {
            let n = flush(&dir, &url);
            if n > 0 {
                println!("{n} match result(s) sent to the backend");
            }
            std::thread::sleep(Duration::from_secs(5));
        })
        .expect("failed to spawn the courier thread");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Fake backend: accepts the first request, rejects the second with a signature error.
    #[test]
    fn results_are_posted_once_and_rejections_are_parked() {
        let dir = std::env::temp_dir().join(format!("dme-results-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("100-1.json"), "{\"match\":1}").unwrap();
        std::fs::write(dir.join("100-2.json"), "{\"match\":2}").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/internal/matches?server=test1", listener.local_addr().unwrap());
        let backend = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (i, stream) in listener.incoming().take(2).enumerate() {
                let mut stream = stream.unwrap();
                // Read until the body arrives (header and body may arrive in separate packets).
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                while !got.ends_with(b"}") {
                    let n = stream.read(&mut buf).unwrap();
                    got.extend_from_slice(&buf[..n]);
                }
                seen.push(String::from_utf8_lossy(&got).to_string());
                let (code, body) = if i == 0 { ("200 OK", "{\"status\":\"recorded\"}") } else { ("403 Forbidden", "{\"error\":\"bad_signature\"}") };
                write!(stream, "HTTP/1.1 {code}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
            seen
        });
        assert_eq!(flush(&dir, &url), 1);
        let seen = backend.join().unwrap();
        assert!(seen[0].starts_with("POST /internal/matches?server=test1 HTTP/1.1"));
        assert!(seen[0].ends_with("{\"match\":1}"));
        assert!(dir.join("100-1.posted").exists() && dir.join("100-2.rejected").exists());
        assert!(pending(&dir).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
