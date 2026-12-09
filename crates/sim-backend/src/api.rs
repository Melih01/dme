//! HTTP API. There are two listeners:
//!
//! - Public (e.g. `api.example.com`, behind a reverse proxy, listening only on 127.0.0.1):
//!   accounts, sessions, profiles, history, leaderboards, friends.
//! - Internal (127.0.0.1 only): the game server's signed match results, the lobby's sanction
//!   list and the lobby's guest accounts (login, name, friendships; see `sim_platform::remote`).
//!   Never exposed externally, and the reverse proxy must not forward to this port. There is no
//!   authentication: the lobby process on the same machine knows the player's identity from the
//!   QUIC session and writes on their behalf.

use crate::rules;
use crate::secret;
use crate::store::{Recorded, StoreError, Store};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sim_net::limit::{AddrLimiter, RateLimit};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Semaphore;

/// General per-IP limit on public endpoints.
const PUBLIC_LIMIT: RateLimit = RateLimit { per_second: 20.0, burst: 60.0 };
/// Per-IP limit on register and login (Argon2 is expensive; this also slows down brute force).
const AUTH_LIMIT: RateLimit = RateLimit { per_second: 0.5, burst: 10.0 };
/// Login attempts per username: 6 per minute, at most 10 in a burst.
const LOGIN_NAME_LIMIT: RateLimit = RateLimit { per_second: 0.1, burst: 10.0 };

/// A game server: which game it hosts and which key it signs its results with.
#[derive(Clone)]
pub struct GameServer {
    pub game: String,
    pub key: [u8; 32],
}

pub struct App {
    pub store: Store,
    pub servers: HashMap<String, GameServer>,
    hashing: Semaphore,
    public: Mutex<AddrLimiter<IpAddr>>,
    auth: Mutex<AddrLimiter<IpAddr>>,
    login_names: Mutex<AddrLimiter<u64>>,
    started: Instant,
}

impl App {
    pub fn new(store: Store, servers: HashMap<String, GameServer>) -> Arc<App> {
        Arc::new(App {
            store,
            servers,
            hashing: Semaphore::new(secret::HASH_CONCURRENCY),
            public: Mutex::new(AddrLimiter::new(PUBLIC_LIMIT, 8192)),
            auth: Mutex::new(AddrLimiter::new(AUTH_LIMIT, 8192)),
            login_names: Mutex::new(AddrLimiter::new(LOGIN_NAME_LIMIT, 8192)),
            started: Instant::now(),
        })
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

/// Error response: `{"error": "<code>"}`. Details (e.g. database errors) are only logged.
pub struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::UsernameTaken => ApiError(StatusCode::CONFLICT, "username_taken"),
            StoreError::NameTaken => ApiError(StatusCode::CONFLICT, "name_taken"),
            StoreError::GuestAlreadyLinked => ApiError(StatusCode::CONFLICT, "guest_already_linked"),
            StoreError::Invalid(what) => ApiError(StatusCode::BAD_REQUEST, what),
            StoreError::Db(e) => {
                eprintln!("database error: {e}");
                ApiError(StatusCode::SERVICE_UNAVAILABLE, "database")
            }
        }
    }
}

type ApiResult = Result<Response, ApiError>;

fn ok(value: Value) -> ApiResult {
    Ok(Json(value).into_response())
}

/// The request's real client address. The API listens only on 127.0.0.1 and the reverse proxy
/// in front of it passes the client address as `X-Real-IP` (or a CDN's `CF-Connecting-IP`);
/// these headers are trusted only when the connection is local.
fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    if peer.ip().is_loopback() {
        for name in ["x-real-ip", "cf-connecting-ip"] {
            if let Some(ip) = headers.get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok()) {
                return ip;
            }
        }
    }
    peer.ip()
}

fn limit(app: &App, which: &Mutex<AddrLimiter<IpAddr>>, ip: IpAddr) -> Result<(), ApiError> {
    if which.lock().unwrap().take(ip, app.now_ms()) {
        Ok(())
    } else {
        Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "rate_limited"))
    }
}

fn bearer(headers: &HeaderMap) -> Option<[u8; 32]> {
    let value = headers.get("authorization")?.to_str().ok()?;
    secret::token_hash(value.strip_prefix("Bearer ")?)
}

/// Resolves the session owner; also applies the general rate limit.
async fn user(app: &App, peer: SocketAddr, headers: &HeaderMap) -> Result<u64, ApiError> {
    limit(app, &app.public, client_ip(peer, headers))?;
    let hash = bearer(headers).ok_or(ApiError(StatusCode::UNAUTHORIZED, "no_session"))?;
    app.store.session_user(&hash).await?.ok_or(ApiError(StatusCode::UNAUTHORIZED, "no_session"))
}

pub fn public_router(app: Arc<App>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/auth/register", post(register))
        .route("/v1/auth/login", post(login))
        .route("/v1/auth/logout", post(logout))
        .route("/v1/me", get(me).patch(update_me))
        .route("/v1/me/inventory", get(my_inventory))
        .route("/v1/me/matches", get(my_matches))
        .route("/v1/players/search", get(search_players))
        .route("/v1/players/{id}", get(player))
        .route("/v1/players/{id}/matches", get(player_matches))
        .route("/v1/leaderboards/{board}", get(leaderboard))
        .route("/v1/friends", get(friends).post(befriend_by_name))
        .route("/v1/friends/{id}", post(befriend).delete(unfriend))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(app)
}

pub fn internal_router(app: Arc<App>) -> Router {
    Router::new()
        .route("/internal/matches", post(record_match))
        .route("/internal/blocked", get(blocked))
        .route("/internal/guests/login", post(guest_login))
        .route("/internal/guests/views", post(guest_views))
        .route("/internal/guests/{id}", delete(guest_delete))
        .route("/internal/guests/{id}/name", post(guest_name))
        .route("/internal/guests/{id}/friends", post(guest_request))
        .route("/internal/guests/{id}/search", get(guest_search))
        .route("/internal/guests/{id}/friends/{other}/accept", post(guest_accept))
        .route("/internal/guests/{id}/friends/{other}", delete(guest_remove))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(app)
}

async fn health(State(app): State<Arc<App>>) -> ApiResult {
    if app.store.ping().await {
        ok(json!({ "ok": true }))
    } else {
        Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "database"))
    }
}

#[derive(Deserialize)]
struct Register {
    username: String,
    password: String,
    /// The device's guest secret (64 hex digits); if given, the password is linked to that account.
    guest_secret: Option<String>,
}

#[derive(Deserialize)]
struct Login {
    username: String,
    password: String,
}

/// Runs Argon2 work on a blocking thread with bounded concurrency (so the async runtime is not blocked).
async fn hashing<T: Send + 'static>(app: &App, work: impl FnOnce() -> T + Send + 'static) -> Result<T, ApiError> {
    let _slot = app.hashing.acquire().await.map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "busy"))?;
    tokio::task::spawn_blocking(work).await.map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
}

async fn start_session(app: &App, user: u64, ip: IpAddr, headers: &HeaderMap) -> ApiResult {
    let (token, hash) = secret::new_token();
    let agent = headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or("");
    app.store.create_session(user, &hash, &ip.to_string(), agent).await?;
    ok(json!({ "token": token, "user_id": user, "expires_in": i64::from(crate::store::SESSION_DAYS) * 86_400 }))
}

async fn register(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Register>,
) -> ApiResult {
    let ip = client_ip(peer, &headers);
    limit(&app, &app.auth, ip)?;
    if !rules::valid_username(&body.username) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_username"));
    }
    if let Some(problem) = rules::password_problem(&body.username, &body.password) {
        return Err(ApiError(StatusCode::BAD_REQUEST, problem));
    }
    let guest = match body.guest_secret.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(hex) => {
            let secret: [u8; 32] = secret::unhex(hex)
                .and_then(|b| b.try_into().ok())
                .ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_guest_secret"))?;
            let found = app.store.guest_by_hash(&sim_platform::accounts::secret_hash(&secret)).await?;
            Some(found.ok_or(ApiError(StatusCode::NOT_FOUND, "guest_not_found"))?)
        }
    };
    let password = body.password;
    let phc = hashing(&app, move || secret::hash_password(&password)).await?;
    let id = app.store.register(&body.username, &phc, guest).await?;
    start_session(&app, id, ip, &headers).await
}

async fn login(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Login>,
) -> ApiResult {
    let ip = client_ip(peer, &headers);
    limit(&app, &app.auth, ip)?;
    let name_key = u64::from_le_bytes(blake3::hash(body.username.to_lowercase().as_bytes()).as_bytes()[..8].try_into().unwrap());
    if !app.login_names.lock().unwrap().take(name_key, app.now_ms()) {
        return Err(ApiError(StatusCode::TOO_MANY_REQUESTS, "rate_limited"));
    }
    if body.password.len() > 4 * rules::MAX_PASSWORD {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "invalid_credentials"));
    }
    let found = app.store.login_lookup(&body.username).await?;
    // A hash is verified even if the user does not exist, so response timing does not reveal
    // whether the username exists.
    let (id, phc) = match found {
        Some((id, phc)) => (Some(id), phc),
        None => (None, secret::dummy_hash().to_string()),
    };
    let password = body.password;
    let valid = hashing(&app, move || secret::verify_password(&password, &phc)).await?;
    let Some(id) = id.filter(|_| valid) else {
        return Err(ApiError(StatusCode::UNAUTHORIZED, "invalid_credentials"));
    };
    if let Some(ban) = app.store.active_sanction(id, &["ban"]).await? {
        return Ok((StatusCode::FORBIDDEN, Json(json!({ "error": "banned", "reason": ban.reason, "until": ban.expires })))
            .into_response());
    }
    start_session(&app, id, ip, &headers).await
}

async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult {
    if let Some(hash) = bearer(&headers) {
        app.store.revoke_session(&hash).await?;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn me(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    let mut profile = app.store.profile(id).await?.ok_or(ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    profile["inventory"] = Value::Array(app.store.inventory(id).await?);
    if let Some(s) = app.store.active_sanction(id, &["ban", "mute", "matchmaking"]).await? {
        profile["sanction"] = json!({ "kind": s.kind, "reason": s.reason, "until": s.expires });
    }
    ok(profile)
}

#[derive(Deserialize)]
struct UpdateMe {
    display_name: Option<String>,
}

async fn update_me(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<UpdateMe>,
) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    if let Some(name) = body.display_name {
        if app.store.active_sanction(id, &["mute"]).await?.is_some() {
            return Err(ApiError(StatusCode::FORBIDDEN, "muted"));
        }
        app.store.set_display_name(id, &name).await?;
    }
    ok(json!({ "ok": true }))
}

async fn my_inventory(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    ok(Value::Array(app.store.inventory(id).await?))
}

#[derive(Deserialize)]
struct Limit {
    limit: Option<i64>,
}

async fn my_matches(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<Limit>,
) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    ok(Value::Array(app.store.matches(id, q.limit.unwrap_or(20)).await?))
}

async fn player(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> ApiResult {
    limit(&app, &app.public, client_ip(peer, &headers))?;
    let mut profile = app.store.profile(id).await?.ok_or(ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    // The username is a login credential; it is not shown to others.
    profile.as_object_mut().map(|o| o.remove("username"));
    ok(profile)
}

async fn player_matches(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Query(q): Query<Limit>,
) -> ApiResult {
    limit(&app, &app.public, client_ip(peer, &headers))?;
    ok(Value::Array(app.store.matches(id, q.limit.unwrap_or(20)).await?))
}

async fn leaderboard(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(board): Path<String>,
    Query(q): Query<Limit>,
) -> ApiResult {
    limit(&app, &app.public, client_ip(peer, &headers))?;
    if !rules::valid_board(&board) {
        return Err(ApiError(StatusCode::NOT_FOUND, "unknown_board"));
    }
    ok(app.store.leaderboard(&board, q.limit.unwrap_or(50)).await?)
}

async fn friends(State(app): State<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    ok(Value::Array(app.store.friends(id).await?))
}

async fn befriend(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(other): Path<u64>,
) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    ok(json!({ "result": app.store.befriend(id, other).await? }))
}

#[derive(Deserialize)]
struct FriendName {
    name: String,
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

fn found(players: Vec<(u64, String)>) -> ApiResult {
    let players: Vec<Value> = players.into_iter().map(|(id, name)| json!({ "id": id, "name": name })).collect();
    ok(json!({ "players": players }))
}

/// Player search: `?q=` matches names containing it or spelled similarly (at most 10).
async fn search_players(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    found(app.store.search_players(id, &q.q, sim_platform::accounts::SEARCH_RESULTS as i64).await?)
}

/// The lobby's player search (the in-game add-friend screen): `{"players": [{"id", "name"}]}`.
async fn guest_search(State(app): State<Arc<App>>, Path(id): Path<u64>, Query(q): Query<SearchQuery>) -> ApiResult {
    found(app.store.search_players(id, &q.q, sim_platform::accounts::SEARCH_RESULTS as i64).await?)
}

/// Players add friends by player name; the relation is stored by ID and survives name changes.
async fn befriend_by_name(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<FriendName>,
) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    let other = app.store.find_by_name(&body.name).await?.ok_or(ApiError(StatusCode::NOT_FOUND, "not_found"))?;
    ok(json!({ "result": app.store.befriend(id, other).await?, "id": other }))
}

async fn unfriend(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(other): Path<u64>,
) -> ApiResult {
    let id = user(&app, peer, &headers).await?;
    ok(json!({ "removed": app.store.unfriend(id, other).await? }))
}

/// Parses the signed result record written by the game server (`MatchResult::to_json`).
pub fn parse_result(text: &str) -> Option<(sim_net::MatchResult, String)> {
    let v: Value = serde_json::from_str(text).ok()?;
    let players = v["players"]
        .as_array()?
        .iter()
        .map(|p| Some((p["player"].as_u64()?, p["score"].as_i64()?)))
        .collect::<Option<Vec<_>>>()?;
    if players.is_empty() || players.len() > 64 {
        return None;
    }
    let result = sim_net::MatchResult {
        match_id: v["match"].as_u64()?,
        tick: u32::try_from(v["tick"].as_u64()?).ok()?,
        final_hash: u128::from_str_radix(v["hash"].as_str()?, 16).ok()?,
        players,
    };
    Some((result, v["sig"].as_str()?.to_string()))
}

#[derive(Deserialize)]
struct ServerQuery {
    server: String,
}

async fn record_match(State(app): State<Arc<App>>, Query(q): Query<ServerQuery>, body: String) -> ApiResult {
    let server = app.servers.get(&q.server).ok_or(ApiError(StatusCode::FORBIDDEN, "unknown_server"))?;
    let (result, signature) = parse_result(&body).ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_result"))?;
    // Scores come from the server-signed record, not the client; if the signature fails, nothing is written.
    if !result.verify(&server.key, &signature) {
        eprintln!("match result with a bad signature from server {} (match {})", q.server, result.match_id);
        return Err(ApiError(StatusCode::FORBIDDEN, "bad_signature"));
    }
    match app.store.record_match(&q.server, &server.game, &result, &signature).await? {
        Recorded::New(id) => ok(json!({ "status": "recorded", "id": id })),
        Recorded::Duplicate => ok(json!({ "status": "duplicate" })),
    }
}

/// `players`: barred from matches (ban or matchmaking sanction); `banned`: barred from the lobby too.
async fn blocked(State(app): State<Arc<App>>) -> ApiResult {
    ok(json!({ "players": app.store.blocked_players().await?, "banned": app.store.banned_players().await? }))
}

#[derive(Deserialize)]
struct GuestLogin {
    /// `sim_platform::accounts::secret_hash` (hex); the secret itself never leaves the lobby.
    secret_hash: String,
    #[serde(default)]
    create: bool,
    /// Name for a new account (chosen by the player); defaults to "Guest XXXX".
    #[serde(default)]
    name: Option<String>,
}

/// Guest login: `{"id", "banned", "view"}`; 404 if there is no account (and creation was not
/// requested). For a new account, 409 if the requested name is taken, 422 if it is invalid (no
/// account is created).
async fn guest_login(State(app): State<Arc<App>>, Json(body): Json<GuestLogin>) -> ApiResult {
    let hash: [u8; 32] = secret::unhex(&body.secret_hash)
        .and_then(|b| b.try_into().ok())
        .ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_secret_hash"))?;
    let (id, banned) = match app.store.guest_login_named(&hash, body.create, body.name.as_deref()).await? {
        crate::store::GuestLogin::Player(id, banned) => (id, banned),
        crate::store::GuestLogin::NotFound => return Err(ApiError(StatusCode::NOT_FOUND, "not_found")),
        crate::store::GuestLogin::NameTaken => return Err(ApiError(StatusCode::CONFLICT, "name_taken")),
        crate::store::GuestLogin::InvalidName => return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_name")),
    };
    let view = app.store.guest_views(&[id]).await?.pop().unwrap_or(Value::Null);
    ok(json!({ "id": id, "banned": banned, "view": view }))
}

#[derive(Deserialize)]
struct GuestIds {
    ids: Vec<u64>,
}

async fn guest_views(State(app): State<Arc<App>>, Json(body): Json<GuestIds>) -> ApiResult {
    ok(json!({ "views": app.store.guest_views(&body.ids).await? }))
}

/// Response to a lobby operation: the outcome code (`sim_platform::accounts::Outcome`) and the
/// current views of the affected players (the lobby updates its cache immediately).
async fn guest_result(app: &App, outcome: sim_platform::accounts::Outcome, ids: &[u64]) -> ApiResult {
    ok(json!({ "result": outcome as u8, "views": app.store.guest_views(ids).await? }))
}

/// Deletes the account at the player's request (lobby `OP_DELETE_ACCOUNT`); returns the outcome
/// and the current views of former friends.
async fn guest_delete(State(app): State<Arc<App>>, Path(id): Path<u64>) -> ApiResult {
    let (outcome, others) = app.store.delete_guest(id).await?;
    guest_result(&app, outcome, &others).await
}

#[derive(Deserialize)]
struct GuestName {
    name: String,
}

async fn guest_name(State(app): State<Arc<App>>, Path(id): Path<u64>, Json(body): Json<GuestName>) -> ApiResult {
    let outcome = app.store.guest_set_name(id, &body.name).await?;
    guest_result(&app, outcome, &[id]).await
}

#[derive(Deserialize)]
struct GuestTarget {
    id: Option<u64>,
    name: Option<String>,
}

/// Friend request: `{"name": "<player name>"}` or `{"id": <id>}`.
async fn guest_request(State(app): State<Arc<App>>, Path(id): Path<u64>, Json(body): Json<GuestTarget>) -> ApiResult {
    let (outcome, other) = match (body.id, body.name) {
        (Some(other), _) => (app.store.guest_request(id, other).await?, Some(other)),
        (None, Some(name)) => app.store.guest_request_by_name(id, &name).await?,
        (None, None) => return Err(ApiError(StatusCode::BAD_REQUEST, "id_or_name")),
    };
    let ids: Vec<u64> = std::iter::once(id).chain(other).collect();
    guest_result(&app, outcome, &ids).await
}

async fn guest_accept(State(app): State<Arc<App>>, Path((id, other)): Path<(u64, u64)>) -> ApiResult {
    let outcome = app.store.guest_accept(id, other).await?;
    guest_result(&app, outcome, &[id, other]).await
}

async fn guest_remove(State(app): State<Arc<App>>, Path((id, other)): Path<(u64, u64)>) -> ApiResult {
    let outcome = app.store.guest_remove(id, other).await?;
    guest_result(&app, outcome, &[id, other]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_results_parse_and_verify() {
        let key = [3u8; 32];
        let r = sim_net::MatchResult { match_id: 9, tick: 3600, final_hash: 0xdead_beef, players: vec![(5, 3), (6, -1)] };
        let (parsed, sig) = parse_result(&r.to_json(&key)).unwrap();
        assert_eq!(parsed, r);
        assert!(parsed.verify(&key, &sig));
        let tampered = r.to_json(&key).replace("\"score\":3", "\"score\":30");
        let (t, sig) = parse_result(&tampered).unwrap();
        assert!(!t.verify(&key, &sig));
        assert!(parse_result("{}").is_none());
        assert!(parse_result("{\"match\":1,\"tick\":1,\"hash\":\"0\",\"players\":[],\"sig\":\"00\"}").is_none());
    }

    #[test]
    fn forwarded_addresses_are_trusted_only_from_the_proxy() {
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", "203.0.113.9".parse().unwrap());
        let local: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "198.51.100.1:5000".parse().unwrap();
        assert_eq!(client_ip(local, &h), "203.0.113.9".parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(remote, &h), remote.ip());
    }
}
