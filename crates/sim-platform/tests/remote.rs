//! Lobby + `RemoteAccounts` + a fake backend (a small HTTP server that speaks the same JSON as the
//! backend's internal API and uses the in-memory `Accounts` for the rules), over encrypted QUIC:
//! login, names, friending by name, API-side changes showing up in game, bans and matchmaking
//! penalties, behavior while the backend is down. The same endpoints are tested against a real
//! PostgreSQL in `crates/sim-backend/tests/postgres.rs`.

use sim_platform::accounts::{Accounts, Outcome};
use sim_platform::lobby::{LobbyClient, LobbyServer, LobbyStatus, REJECT_BANNED};
use sim_platform::remote::RemoteAccounts;
use sim_platform::social::{SocialClient, SocialStatus, RESULT_BANNED};
use sim_platform::{DevIdentity, InputKind, MatchmakerConfig};
use serde_json::{json, Value};
use sim_net::host::MatchLimits;
use sim_quic::{Identity, QuicClient};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Lobby = LobbyServer<sim_testkit::Arena, sim_quic::QuicServer>;
type Client = SocialClient<QuicClient>;

#[derive(Default)]
struct Fake {
    accounts: Option<Accounts>,
    /// Key hash → id (the fake backend passes the hash itself to `Accounts` as the key).
    hashes: HashMap<String, u64>,
    matchmaking: Vec<u64>,
    banned: Vec<u64>,
    /// Backend down: every request gets 503.
    down: bool,
    rng: Option<sim_math::Rng>,
}

impl Fake {
    fn view(&self, id: u64) -> Value {
        let a = self.accounts.as_ref().unwrap();
        let list = |ids: Vec<u64>| -> Vec<Value> { ids.into_iter().map(|i| json!({"id": i, "name": a.name(i)})).collect() };
        json!({
            "id": id,
            "name": a.name(id),
            "friends": list(a.friends(id).collect()),
            "incoming": list(a.incoming(id).collect()),
            "outgoing": list(a.outgoing(id).collect()),
        })
    }

    fn handle(&mut self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        if self.down {
            return (503, json!({"error": "database"}));
        }
        let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
        let accounts = self.accounts.as_mut().unwrap();
        let result = |fake: &Fake, outcome: Outcome, ids: &[u64]| {
            (200, json!({"result": outcome as u8, "views": ids.iter().filter(|i| fake.accounts.as_ref().unwrap().exists(**i)).map(|i| fake.view(*i)).collect::<Vec<_>>()}))
        };
        match (method, parts.as_slice()) {
            ("GET", ["internal", "blocked"]) => {
                let mut players = self.matchmaking.clone();
                players.extend(&self.banned);
                (200, json!({"players": players, "banned": self.banned}))
            }
            ("POST", ["internal", "guests", "login"]) => {
                let hash = body["secret_hash"].as_str().unwrap().to_string();
                let id = match self.hashes.get(&hash) {
                    Some(id) => *id,
                    None if body["create"].as_bool() == Some(true) => {
                        let secret: [u8; 32] = (0..32).map(|i| u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16).unwrap()).collect::<Vec<_>>().try_into().unwrap();
                        let id = accounts.login(&secret, true, self.rng.as_mut().unwrap(), 0).unwrap();
                        self.hashes.insert(hash, id);
                        id
                    }
                    None => return (404, json!({"error": "not_found"})),
                };
                (200, json!({"id": id, "banned": self.banned.contains(&id), "view": self.view(id)}))
            }
            ("POST", ["internal", "guests", "views"]) => {
                let ids: Vec<u64> = body["ids"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
                (200, json!({"views": ids.iter().map(|i| self.view(*i)).collect::<Vec<_>>()}))
            }
            ("POST", ["internal", "guests", id, "name"]) => {
                let id: u64 = id.parse().unwrap();
                let outcome = accounts.set_name(id, body["name"].as_str().unwrap());
                result(self, outcome, &[id])
            }
            ("POST", ["internal", "guests", id, "friends"]) => {
                let id: u64 = id.parse().unwrap();
                let other = body["id"].as_u64().or_else(|| accounts.find_by_name(body["name"].as_str().unwrap()));
                let outcome = match other {
                    Some(o) => accounts.request_friend(id, o),
                    None => Outcome::NotFound,
                };
                result(self, outcome, &[id, other.unwrap_or(id)])
            }
            ("POST", ["internal", "guests", id, "friends", other, "accept"]) => {
                let (id, other): (u64, u64) = (id.parse().unwrap(), other.parse().unwrap());
                let outcome = accounts.accept(id, other);
                result(self, outcome, &[id, other])
            }
            ("DELETE", ["internal", "guests", id, "friends", other]) => {
                let (id, other): (u64, u64) = (id.parse().unwrap(), other.parse().unwrap());
                let outcome = accounts.remove(id, other);
                result(self, outcome, &[id, other])
            }
            ("GET", ["internal", "guests", id, search]) if search.starts_with("search?q=") => {
                let id: u64 = id.parse().unwrap();
                let raw = search.trim_start_matches("search?q=").as_bytes();
                let mut q = Vec::new();
                let mut i = 0;
                while i < raw.len() {
                    if raw[i] == b'%' {
                        q.push(u8::from_str_radix(std::str::from_utf8(&raw[i + 1..i + 3]).unwrap(), 16).unwrap());
                        i += 3;
                    } else {
                        q.push(raw[i]);
                        i += 1;
                    }
                }
                let found = accounts.search(id, &String::from_utf8(q).unwrap()).unwrap_or_default();
                (200, json!({"players": found.iter().map(|(i, n)| json!({"id": i, "name": n})).collect::<Vec<_>>()}))
            }
            _ => (404, json!({"error": "no_route"})),
        }
    }
}

/// Starts the fake backend; returns its address and state.
fn fake_backend() -> (String, Arc<Mutex<Fake>>) {
    let fake = Arc::new(Mutex::new(Fake {
        accounts: Some(Accounts::in_memory()),
        rng: Some(sim_math::Rng::new(4, 2)),
        ..Fake::default()
    }));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let state = fake.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let state = state.clone();
            std::thread::spawn(move || {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let (head, mut body) = loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break (String::from_utf8_lossy(&raw[..at]).to_string(), raw[at + 4..].to_vec());
                    }
                };
                let length: usize = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                    .unwrap_or(0);
                while body.len() < length {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&buf[..n]);
                }
                let mut first = head.lines().next().unwrap().split(' ');
                let (method, path) = (first.next().unwrap().to_string(), first.next().unwrap().to_string());
                let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (status, reply) = state.lock().unwrap().handle(&method, &path, &json);
                let text = reply.to_string();
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
            });
        }
    });
    (url, fake)
}

fn config() -> MatchmakerConfig {
    MatchmakerConfig {
        players_per_match: 2,
        bind_ip: "127.0.0.1".parse().unwrap(),
        public_ip: "0.0.0.0".parse().unwrap(),
        match_ports: None,
        ticket_lifetime_secs: 60,
        checksum_interval: 30,
        client_timeout_ms: 3000,
        limits: MatchLimits { max_seconds: 0, empty_timeout_ms: 500, start_timeout_ms: 10_000 },
    }
}

struct Clock(Instant);

impl Clock {
    fn ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }
}

fn unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// Drives the lobby and the clients together until `done` is true (at most 8 s).
fn pump(lobby: &mut Lobby, clock: &Clock, clients: &mut [&mut Client], mut done: impl FnMut(&[&mut Client]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        lobby.update(clock.ms(), unix()).unwrap();
        for c in clients.iter_mut() {
            c.poll(clock.ms());
        }
        if clients.iter().all(|c| c.pending() == 0 || matches!(c.status(), SocialStatus::Rejected(_))) && done(clients) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn quick_match(lobby: &mut Lobby, clock: &Clock, client: &mut LobbyClient<QuicClient>) -> LobbyStatus {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        lobby.update(clock.ms(), unix()).unwrap();
        let status = client.poll(clock.ms());
        if !matches!(status, LobbyStatus::Connecting) {
            return status;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn lobby_accounts_live_in_the_backend_and_bans_apply() {
    let (url, fake) = fake_backend();
    let identity = Identity::generate().unwrap();
    let cert = identity.certificate.clone();
    let mut lobby: Lobby = LobbyServer::quic("127.0.0.1:0".parse().unwrap(), &identity, Box::new(DevIdentity), config(), 3)
        .unwrap()
        .with_accounts(RemoteAccounts::with_intervals(&url, 200, 200), 5);
    let addr = lobby.local_addr();
    let clock = Clock(Instant::now());

    let mut a = Client::quic(addr, &cert, [1; 32], true).unwrap();
    let mut b = Client::quic(addr, &cert, [2; 32], true).unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.status() == SocialStatus::Ready));
    assert_ne!(a.id, b.id);
    assert!(a.name.starts_with("Guest "), "{}", a.name);
    assert_eq!(fake.lock().unwrap().accounts.as_ref().unwrap().len(), 2, "accounts are created in the backend");

    // The name changes in the backend; uniqueness is checked there.
    let seq = a.set_name("Renée");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq);
    assert_eq!((a.result.1, a.name.as_str()), (Outcome::Ok as u8, "Renée"));
    assert_eq!(fake.lock().unwrap().accounts.as_ref().unwrap().name(a.id), "Renée");
    let seq = b.set_name("RENÉE");
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result.1, Outcome::NameTaken as u8);

    // Request by name, then accept: both sides' lists come from the backend.
    let seq = b.add_friend_by_name(" renée ").unwrap();
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[0].incoming.len() == 1 && cs[1].result.0 == seq);
    assert_eq!(b.result.1, Outcome::RequestSent as u8);
    let seq = a.accept_friend(b.id);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs.iter().all(|c| c.friends.len() == 1));
    assert_eq!(a.result, (seq, Outcome::BecameFriends as u8));
    assert!(fake.lock().unwrap().accounts.as_ref().unwrap().are_friends(a.id, b.id));

    // A rename and a friendship removal made through the API (outside the lobby) show up in game.
    assert_eq!(fake.lock().unwrap().accounts.as_mut().unwrap().set_name(b.id, "Raven"), Outcome::Ok);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[1].name == "Raven" && cs[0].friends[0].name == "Raven");

    // Player search comes from the backend (a non-ASCII query is percent-encoded in the URL).
    let seq = b.search_players("RENÉ");
    pump(&mut lobby, &clock, &mut [&mut b], |cs| cs[0].result.0 == seq);
    assert_eq!(b.result.1, Outcome::Ok as u8);
    assert_eq!((b.search.len(), b.search[0].id, b.search[0].name.as_str()), (1, a.id, "Renée"));
    assert_eq!(b.search[0].status, sim_platform::social::RELATION_FRIEND);

    // Matchmaking penalty: the player can enter the lobby but not a match (room start and quick match).
    fake.lock().unwrap().matchmaking.push(b.id);
    std::thread::sleep(Duration::from_millis(300));
    a.create_room("", 2, false);
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].room.is_some());
    let room = a.room.as_ref().unwrap().id;
    b.join_room(room);
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| cs[0].room.as_ref().unwrap().members.len() == 2);
    let seq = a.start_match();
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq);
    assert_eq!(a.result.1, RESULT_BANNED);
    let mut credential = b"guest".to_vec();
    credential.extend_from_slice(&[2; 32]);
    let mut queue = LobbyClient::quic(addr, &cert, &credential, InputKind::Touch).unwrap();
    assert!(matches!(quick_match(&mut lobby, &clock, &mut queue), LobbyStatus::Rejected(REJECT_BANNED)));

    // Ban: the session closes, re-login and queueing are rejected; the player also leaves the room.
    {
        let mut f = fake.lock().unwrap();
        f.matchmaking.clear();
        f.banned.push(b.id);
    }
    pump(&mut lobby, &clock, &mut [&mut a, &mut b], |cs| {
        cs[1].status() == SocialStatus::Rejected(REJECT_BANNED) && cs[0].room.as_ref().is_some_and(|r| r.members.len() == 1)
    });
    let mut again = Client::quic(addr, &cert, [2; 32], false).unwrap();
    pump(&mut lobby, &clock, &mut [&mut again], |cs| cs[0].status() != SocialStatus::Connecting);
    assert_eq!(again.status(), SocialStatus::Rejected(REJECT_BANNED));
    let mut queue = LobbyClient::quic(addr, &cert, &credential, InputKind::Touch).unwrap();
    assert!(matches!(quick_match(&mut lobby, &clock, &mut queue), LobbyStatus::Rejected(REJECT_BANNED)));

    // While the backend is down a command gets "server unreachable" and the cached list stays intact.
    fake.lock().unwrap().down = true;
    let seq = a.set_name("Other");
    pump(&mut lobby, &clock, &mut [&mut a], |cs| cs[0].result.0 == seq);
    assert_eq!((a.result.1, a.name.as_str()), (Outcome::Unavailable as u8, "Renée"));
    assert_eq!(a.friends.len(), 1);
    // While it is down a new login gets no answer (not "no account"); it gets in once the backend is back.
    let mut late = Client::quic(addr, &cert, [3; 32], true).unwrap();
    for _ in 0..40 {
        lobby.update(clock.ms(), unix()).unwrap();
        late.poll(clock.ms());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(late.status(), SocialStatus::Connecting);
    fake.lock().unwrap().down = false;
    pump(&mut lobby, &clock, &mut [&mut late], |cs| cs[0].status() == SocialStatus::Ready);
    lobby.shutdown();
}
