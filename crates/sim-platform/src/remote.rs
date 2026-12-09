//! Production implementation of the lobby's account store: guest accounts, player names,
//! friendships and sanctions live in the PostgreSQL backend (`dme-api`, internal endpoint
//! `127.0.0.1:8082`); the in-game friend list and the API read the same tables.
//!
//! Why "in-memory cache + background HTTP" rather than a blocking HTTP request per call: the
//! lobby is a single-threaded loop; on every ping it rebuilds the session's profile, room,
//! friends and requests with their names (thousands of name reads per second). If each of those
//! were a network request, or if writes blocked the loop, a momentary backend slowdown or
//! restart would freeze the whole lobby (queue, rooms, match creation). Instead:
//!
//! - Reads are always answered immediately from memory. The view of online players (name,
//!   friends, requests) comes from the backend on login and after every write, and is refreshed
//!   every `refresh_ms` (which is also how name or friend changes made through the API show up).
//! - Writes (login, name, request, accept, delete) go to worker threads and return `Pending`
//!   until the reply arrives. The lobby does not acknowledge the client's command; the client
//!   retries it and gets the result once the reply is in. Rule checks (name uniqueness, limits)
//!   happen in one place, in the backend, inside a transaction, so several lobbies can safely
//!   write to the same accounts.
//! - If the backend is down, logins get no answer (the client retries and its account is not
//!   lost; it is never told "no account"), and commands get `Outcome::Unavailable`. Cached data
//!   is left intact.
//! - The sanction list (`GET /internal/blocked`) is polled every `blocked_poll`; it is also
//!   checked on login (so a newly banned player cannot get in before the list refreshes).
//!
//! The lobby's own file (`<game>-accounts.db`) is no longer used; it is imported once with
//! `dme-api import-accounts`.

use crate::accounts::{clean_name, search_key, secret_hash, AccountStore, Block, Login, Outcome};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximum concurrent requests to the backend.
const WORKERS: usize = 4;
/// Refresh interval for the views of online players.
pub const REFRESH_MS: u64 = 10_000;
/// Polling interval for the sanction list.
pub const BLOCKED_POLL_MS: u64 = 15_000;
/// Unclaimed replies (the client gave up) are discarded after this long.
const REPLY_TTL_MS: u64 = 30_000;
/// An offline player's view is evicted from memory if unused for this long.
const IDLE_MS: u64 = 120_000;
/// Maximum players per refresh request.
const REFRESH_CHUNK: usize = 500;
const TIMEOUT: Duration = Duration::from_secs(5);

/// Sends a request to `http://host:port/path` and returns the status code and body. Plain
/// HTTP/1.1 only (the internal endpoint is on 127.0.0.1); the connection is closed after each
/// request.
pub fn http(method: &str, url: &str, body: Option<&str>, timeout: Duration) -> Option<(u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(h, p)| (h, format!("/{p}")));
    let addr = std::net::ToSocketAddrs::to_socket_addrs(hostport).ok()?.next()?;
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(3))).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let body = body.unwrap_or("");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(_) if !raw.is_empty() => break,
            Err(_) => return None,
        }
    }
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut payload = raw[split + 4..].to_vec();
    let status = head.split(' ').nth(1)?.parse().ok()?;
    if head.lines().any(|l| l.to_ascii_lowercase().replace(' ', "") == "transfer-encoding:chunked") {
        payload = dechunk(&payload)?;
    }
    Some((status, String::from_utf8(payload).ok()?))
}

fn dechunk(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = data.windows(2).position(|w| w == b"\r\n")?;
        let size_text = std::str::from_utf8(&data[..line]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        data = &data[line + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(data.get(..size)?);
        data = data.get(size + 2..)?;
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A write sent to the backend; if the same call is repeated (the client retried the command),
/// no new request is made and the reply to the first one is awaited.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Call {
    /// Login (secret hash, create if missing, name for the new account).
    Login([u8; 32], bool, Option<String>),
    /// Deletes the account.
    Delete(u64),
    Name(u64, String),
    AddName(u64, String),
    Add(u64, u64),
    Accept(u64, u64),
    Remove(u64, u64),
    /// Player search (searcher, query in `search_key` form). A read, but the reply comes over the network.
    Search(u64, String),
}

/// Percent-encodes a URL query value (every byte other than letters, digits and `-_.~` becomes `%XX`).
fn query_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl Call {
    fn request(&self) -> (&'static str, String, Option<String>) {
        match self {
            Call::Login(hash, create, name) => (
                "POST",
                "/internal/guests/login".into(),
                Some(json!({"secret_hash": hex(hash), "create": create, "name": name}).to_string()),
            ),
            Call::Delete(id) => ("DELETE", format!("/internal/guests/{id}"), None),
            Call::Name(id, name) => ("POST", format!("/internal/guests/{id}/name"), Some(json!({"name": name}).to_string())),
            Call::AddName(id, name) => ("POST", format!("/internal/guests/{id}/friends"), Some(json!({"name": name}).to_string())),
            Call::Add(id, to) => ("POST", format!("/internal/guests/{id}/friends"), Some(json!({"id": to}).to_string())),
            Call::Accept(me, from) => ("POST", format!("/internal/guests/{me}/friends/{from}/accept"), None),
            Call::Remove(me, other) => ("DELETE", format!("/internal/guests/{me}/friends/{other}"), None),
            Call::Search(me, q) => ("GET", format!("/internal/guests/{me}/search?q={}", query_escape(q)), None),
        }
    }
}

#[derive(Clone, Debug)]
enum Reply {
    Login(Login),
    Outcome(Outcome),
    Found(Vec<(u64, String)>),
}

struct Job {
    call: Option<Call>,
    method: &'static str,
    path: String,
    body: Option<String>,
}

enum Done {
    /// A `None` call is a view refresh.
    Call(Option<Call>, Option<(u16, Value)>),
    Blocked(Value),
}

#[derive(Clone, Debug, Default)]
struct View {
    name: String,
    friends: Vec<u64>,
    incoming: Vec<u64>,
    outgoing: Vec<u64>,
    used_ms: u64,
}

/// Account store backed by the PostgreSQL backend (see the module documentation).
pub struct RemoteAccounts {
    base: String,
    jobs: Sender<Job>,
    done: Receiver<Done>,
    /// In-flight (`None`) and unclaimed (`Some`) writes, with their start time.
    calls: HashMap<Call, (Option<Reply>, u64)>,
    /// Secret hash → id (for players whose view is in memory).
    logins: HashMap<[u8; 32], u64>,
    views: HashMap<u64, View>,
    names: HashMap<u64, String>,
    blocked: HashMap<u64, Block>,
    now_ms: u64,
    last_refresh_ms: u64,
    refresh_ms: u64,
    failures: u64,
    last_error_log_ms: Option<u64>,
}

impl RemoteAccounts {
    /// `base` is the internal endpoint's address, e.g. `http://127.0.0.1:8082`. Starts the worker
    /// threads and the sanction list poller; waits for nothing (the backend may come up later).
    pub fn new(base: &str) -> Self {
        Self::with_intervals(base, REFRESH_MS, BLOCKED_POLL_MS)
    }

    /// With configurable refresh intervals (for tests).
    pub fn with_intervals(base: &str, refresh_ms: u64, blocked_poll_ms: u64) -> Self {
        let base = base.trim_end_matches('/').to_string();
        let (jobs, inbox) = channel::<Job>();
        let (done_tx, done) = channel::<Done>();
        let inbox = Arc::new(Mutex::new(inbox));
        for i in 0..WORKERS {
            let (inbox, done_tx, base) = (inbox.clone(), done_tx.clone(), base.clone());
            std::thread::Builder::new()
                .name(format!("account-request-{i}"))
                .spawn(move || loop {
                    let job = match inbox.lock().unwrap().recv() {
                        Ok(job) => job,
                        Err(_) => return,
                    };
                    let reply = http(job.method, &format!("{base}{}", job.path), job.body.as_deref(), TIMEOUT)
                        .map(|(status, text)| (status, serde_json::from_str(&text).unwrap_or(Value::Null)));
                    if done_tx.send(Done::Call(job.call, reply)).is_err() {
                        return;
                    }
                })
                .expect("failed to spawn account worker thread");
        }
        let poll_base = base.clone();
        std::thread::Builder::new()
            .name("blocked-list".into())
            .spawn(move || loop {
                if let Some((200, text)) = http("GET", &format!("{poll_base}/internal/blocked"), None, TIMEOUT) {
                    if let Ok(v) = serde_json::from_str(&text) {
                        if done_tx.send(Done::Blocked(v)).is_err() {
                            return;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(blocked_poll_ms));
            })
            .expect("failed to spawn sanction list thread");
        RemoteAccounts {
            base,
            jobs,
            done,
            calls: HashMap::new(),
            logins: HashMap::new(),
            views: HashMap::new(),
            names: HashMap::new(),
            blocked: HashMap::new(),
            now_ms: 0,
            last_refresh_ms: 0,
            refresh_ms,
            failures: 0,
            last_error_log_ms: None,
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// Number of requests that failed to reach the backend.
    pub fn failures(&self) -> u64 {
        self.failures
    }

    /// Takes the write's reply if it has arrived; otherwise returns `None` (starting the request if needed).
    fn call(&mut self, call: Call) -> Option<Reply> {
        match self.calls.get(&call) {
            Some((Some(_), _)) => self.calls.remove(&call).and_then(|(reply, _)| reply),
            Some((None, _)) => None,
            None => {
                let (method, path, body) = call.request();
                if self.jobs.send(Job { call: Some(call.clone()), method, path, body }).is_ok() {
                    self.calls.insert(call, (None, self.now_ms));
                }
                None
            }
        }
    }

    fn outcome(&mut self, call: Call) -> Outcome {
        match self.call(call) {
            Some(Reply::Outcome(o)) => o,
            Some(Reply::Login(_) | Reply::Found(_)) => Outcome::Unavailable,
            None => Outcome::Pending,
        }
    }

    fn apply_view(&mut self, v: &Value) {
        let (Some(id), Some(name)) = (v["id"].as_u64(), v["name"].as_str()) else { return };
        self.names.insert(id, name.to_string());
        let mut lists: [Vec<u64>; 3] = Default::default();
        for (key, list) in ["friends", "incoming", "outgoing"].iter().zip(lists.iter_mut()) {
            for e in v[*key].as_array().into_iter().flatten() {
                let (Some(other), Some(n)) = (e["id"].as_u64(), e["name"].as_str()) else { continue };
                self.names.insert(other, n.to_string());
                list.push(other);
            }
        }
        let [friends, incoming, outgoing] = lists;
        let used_ms = self.views.get(&id).map_or(self.now_ms, |old| old.used_ms);
        self.views.insert(id, View { name: name.to_string(), friends, incoming, outgoing, used_ms });
    }

    fn apply_views(&mut self, v: &Value) {
        for view in v["views"].as_array().into_iter().flatten() {
            self.apply_view(view);
        }
    }

    fn failed(&mut self, what: &str, status: Option<u16>) {
        self.failures += 1;
        if self.last_error_log_ms.is_none_or(|t| self.now_ms.saturating_sub(t) >= 10_000) {
            self.last_error_log_ms = Some(self.now_ms);
            match status {
                Some(s) => eprintln!("account backend returned {s} for {what} request ({} failures)", self.failures),
                None => eprintln!("account backend ({}) unreachable: {what} ({} failures)", self.base, self.failures),
            }
        }
    }

    fn apply(&mut self, done: Done) {
        match done {
            Done::Blocked(v) => {
                self.blocked.clear();
                for (key, block) in [("players", Block::Matchmaking), ("banned", Block::Banned)] {
                    for id in v[key].as_array().into_iter().flatten().filter_map(Value::as_u64) {
                        self.blocked.insert(id, block);
                    }
                }
            }
            Done::Call(None, reply) => match reply {
                Some((200, v)) => self.apply_views(&v),
                other => self.failed("view", other.map(|r| r.0)),
            },
            Done::Call(Some(call), reply) => {
                let result = match (&call, reply) {
                    (Call::Login(hash, ..), Some((200, v))) => match (v["id"].as_u64(), v["view"].is_object()) {
                        (Some(id), true) => {
                            self.apply_view(&v["view"]);
                            if let Some(view) = self.views.get_mut(&id) {
                                view.used_ms = self.now_ms;
                            }
                            self.logins.insert(*hash, id);
                            if v["banned"].as_bool() == Some(true) {
                                self.blocked.insert(id, Block::Banned);
                                Some(Reply::Login(Login::Banned))
                            } else {
                                if self.blocked.get(&id) == Some(&Block::Banned) {
                                    self.blocked.remove(&id);
                                }
                                Some(Reply::Login(Login::Player(id)))
                            }
                        }
                        _ => {
                            self.failed("login", Some(200));
                            None
                        }
                    },
                    (Call::Login(..), Some((404, _))) => Some(Reply::Login(Login::NotFound)),
                    (Call::Login(..), Some((409, _))) => Some(Reply::Login(Login::NameTaken)),
                    (Call::Login(..), Some((422, _))) => Some(Reply::Login(Login::InvalidName)),
                    // Backend down or erroring: the login stays unanswered and is retried when the
                    // client resends (answering "no account" could make the client create a new one).
                    (Call::Login(..), other) => {
                        self.failed("login", other.map(|r| r.0));
                        None
                    }
                    (Call::Search(..), Some((200, v))) => {
                        let mut found = Vec::new();
                        for p in v["players"].as_array().into_iter().flatten() {
                            let (Some(id), Some(name)) = (p["id"].as_u64(), p["name"].as_str()) else { continue };
                            self.names.insert(id, name.to_string());
                            found.push((id, name.to_string()));
                        }
                        Some(Reply::Found(found))
                    }
                    (_, Some((200, v))) => {
                        self.apply_views(&v);
                        let outcome = v["result"].as_u64().and_then(|r| u8::try_from(r).ok()).and_then(Outcome::from_u8);
                        Some(Reply::Outcome(outcome.unwrap_or(Outcome::Unavailable)))
                    }
                    (_, other) => {
                        self.failed("account operation", other.map(|r| r.0));
                        Some(Reply::Outcome(Outcome::Unavailable))
                    }
                };
                match result {
                    Some(reply) => {
                        if let Some(entry) = self.calls.get_mut(&call) {
                            entry.0 = Some(reply);
                        }
                    }
                    None => {
                        self.calls.remove(&call);
                    }
                }
            }
        }
    }

    fn refresh(&mut self) {
        let ids: Vec<u64> = self.views.keys().copied().collect();
        for chunk in ids.chunks(REFRESH_CHUNK) {
            let body = json!({ "ids": chunk }).to_string();
            let _ = self.jobs.send(Job { call: None, method: "POST", path: "/internal/guests/views".into(), body: Some(body) });
        }
    }
}

impl AccountStore for RemoteAccounts {
    fn login(&mut self, secret: &[u8; 32], create: bool, name: Option<&str>, _rng: &mut sim_math::Rng, _now_unix: u64) -> Login {
        let hash = secret_hash(secret);
        if let Some(id) = self.logins.get(&hash).copied() {
            if let Some(view) = self.views.get_mut(&id) {
                view.used_ms = self.now_ms;
                return if self.block(id) == Block::Banned { Login::Banned } else { Login::Player(id) };
            }
        }
        let name = match name.map(clean_name) {
            None => None,
            Some(None) => return Login::InvalidName,
            Some(Some(n)) => Some(n),
        };
        match self.call(Call::Login(hash, create, name)) {
            Some(Reply::Login(login)) => login,
            Some(_) | None => Login::Pending,
        }
    }

    fn name(&self, id: u64) -> &str {
        self.names.get(&id).map_or("?", String::as_str)
    }

    fn set_name(&mut self, id: u64, name: &str) -> Outcome {
        let Some(name) = clean_name(name) else { return Outcome::InvalidName };
        self.outcome(Call::Name(id, name))
    }

    fn delete_account(&mut self, id: u64) -> Outcome {
        let outcome = self.outcome(Call::Delete(id));
        if outcome == Outcome::Ok {
            self.views.remove(&id);
            self.names.remove(&id);
            self.logins.retain(|_, v| *v != id);
            self.blocked.remove(&id);
        }
        outcome
    }

    fn request_friend_by_name(&mut self, from: u64, name: &str) -> Outcome {
        let Some(name) = clean_name(name) else { return Outcome::NotFound };
        self.outcome(Call::AddName(from, name))
    }

    fn search(&mut self, from: u64, query: &str) -> Result<Vec<(u64, String)>, Outcome> {
        let Some(q) = search_key(query) else { return Err(Outcome::InvalidName) };
        match self.call(Call::Search(from, q)) {
            Some(Reply::Found(list)) => Ok(list),
            Some(Reply::Outcome(o)) => Err(o),
            Some(Reply::Login(_)) => Err(Outcome::Unavailable),
            None => Err(Outcome::Pending),
        }
    }

    fn request_friend(&mut self, from: u64, to: u64) -> Outcome {
        if from == to {
            return Outcome::Yourself;
        }
        self.outcome(Call::Add(from, to))
    }

    fn accept(&mut self, me: u64, from: u64) -> Outcome {
        self.outcome(Call::Accept(me, from))
    }

    fn remove(&mut self, me: u64, other: u64) -> Outcome {
        self.outcome(Call::Remove(me, other))
    }

    fn friends(&self, id: u64) -> Vec<u64> {
        self.views.get(&id).map(|v| v.friends.clone()).unwrap_or_default()
    }

    fn incoming(&self, id: u64) -> Vec<u64> {
        self.views.get(&id).map(|v| v.incoming.clone()).unwrap_or_default()
    }

    fn outgoing(&self, id: u64) -> Vec<u64> {
        self.views.get(&id).map(|v| v.outgoing.clone()).unwrap_or_default()
    }

    fn are_friends(&self, a: u64, b: u64) -> bool {
        self.views.get(&a).is_some_and(|v| v.friends.contains(&b))
    }

    fn block(&self, id: u64) -> Block {
        self.blocked.get(&id).copied().unwrap_or(Block::None)
    }

    fn len(&self) -> usize {
        self.views.len()
    }

    fn update(&mut self, now_ms: u64, online: &[u64]) -> std::io::Result<()> {
        self.now_ms = now_ms;
        while let Ok(done) = self.done.try_recv() {
            self.apply(done);
        }
        for id in online {
            if let Some(view) = self.views.get_mut(id) {
                view.used_ms = now_ms;
            }
        }
        if now_ms.saturating_sub(self.last_refresh_ms) >= self.refresh_ms {
            self.last_refresh_ms = now_ms;
            self.views.retain(|_, v| now_ms.saturating_sub(v.used_ms) < IDLE_MS);
            let views = &self.views;
            self.logins.retain(|_, id| views.contains_key(id));
            self.names.clear();
            for (id, v) in &self.views {
                self.names.insert(*id, v.name.clone());
            }
            // Friend names come back with the refresh reply; until then they are rebuilt from the old views.
            self.calls.retain(|_, (_, at)| now_ms.saturating_sub(*at) < REPLY_TTL_MS);
            self.refresh();
        }
        Ok(())
    }

    /// Writes are persisted by the backend immediately; there is nothing to write.
    fn save(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_bodies_are_decoded() {
        assert_eq!(dechunk(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n").unwrap(), b"Wikipedia");
        assert!(dechunk(b"9\r\nshort\r\n").is_none());
    }

    #[test]
    fn unreachable_backend_keeps_logins_pending_and_fails_commands() {
        // A closed port: the connection is refused immediately.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut store = RemoteAccounts::with_intervals(&format!("http://127.0.0.1:{port}"), 60_000, 60_000);
        let mut rng = sim_math::Rng::new(1, 1);
        assert_eq!(store.login(&[1; 32], true, None, &mut rng, 0), Login::Pending);
        assert_eq!(store.set_name(7, ""), Outcome::InvalidName);
        assert_eq!(store.request_friend(7, 7), Outcome::Yourself);
        assert_eq!(store.set_name(7, "Zoë"), Outcome::Pending);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut result = Outcome::Pending;
        while result == Outcome::Pending {
            assert!(std::time::Instant::now() < deadline, "no reply arrived");
            std::thread::sleep(Duration::from_millis(10));
            store.update(10, &[]).unwrap();
            result = store.set_name(7, "Zoë");
        }
        assert_eq!(result, Outcome::Unavailable);
        // A login never turns into "no account"; it is retried.
        assert_eq!(store.login(&[1; 32], true, None, &mut rng, 0), Login::Pending);
        assert!(store.failures() >= 1);
    }
}
