//! PostgreSQL layer (SQLx). Queries are prepared at runtime (no database is needed at
//! compile time); every value is bound as a parameter, never spliced into the SQL text.

use crate::rules::{self, Outcome};
use sim_platform::accounts::{AccountRecord, Outcome as Social, MAX_FRIENDS, MAX_INCOMING, MAX_OUTGOING};
use sim_platform::accounts::name_key;
use serde_json::{json, Value};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SESSION_DAYS: i32 = 30;
/// How long a session lookup stays cached in memory, so not every request hits the database.
const SESSION_CACHE: Duration = Duration::from_secs(60);
/// How long leaderboards stay cached in memory; cleared whenever a match is recorded.
const BOARD_CACHE: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum StoreError {
    UsernameTaken,
    NameTaken,
    GuestAlreadyLinked,
    Invalid(&'static str),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        StoreError::Db(e)
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::UsernameTaken => write!(f, "username taken"),
            StoreError::NameTaken => write!(f, "player name taken"),
            StoreError::GuestAlreadyLinked => write!(f, "guest account already has a password linked"),
            StoreError::Invalid(what) => write!(f, "invalid: {what}"),
            StoreError::Db(e) => write!(f, "database: {e}"),
        }
    }
}

impl std::error::Error for StoreError {}

fn unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some("23505"))
}

/// Outcome of recording a match.
#[derive(Debug, PartialEq, Eq)]
pub enum Recorded {
    New(i64),
    Duplicate,
}

/// An active sanction.
#[derive(Debug, Clone)]
pub struct Sanction {
    pub kind: String,
    pub reason: String,
    /// Unix seconds; `None` means indefinite.
    pub expires: Option<i64>,
}

#[derive(Default)]
struct Cache {
    sessions: HashMap<[u8; 32], (u64, Instant)>,
    boards: HashMap<(String, i64), (Value, Instant)>,
}

pub struct Store {
    pub pool: PgPool,
    cache: Mutex<Cache>,
}

fn guest_name(id: u64) -> String {
    let code = sim_platform::accounts::friend_code(id);
    format!("{}{}", sim_platform::accounts::GUEST_PREFIX, &code[5..])
}

/// Summary of a file import (`dme-api import-accounts`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Newly created accounts.
    pub created: usize,
    /// Accounts already imported (same key, same ID).
    pub existing: usize,
    /// Accounts whose key already belongs to another ID (e.g. from another game's file): they
    /// are mapped to that ID and their friendships move there.
    pub merged: usize,
    /// Accounts that got a guest name because their name belongs to another player.
    pub renamed: usize,
    pub friendships: usize,
    pub requests: usize,
}

/// Result of a guest login (`Store::guest_login_named`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestLogin {
    /// (ID, is banned)
    Player(u64, bool),
    NotFound,
    NameTaken,
    InvalidName,
}

/// Creates a player profile. If the name is taken (unique index), a non-conflicting
/// "Guest <full code>" name derived from the ID is used instead (with a number appended if that
/// is taken too). A name conflict does not abort the transaction (ON CONFLICT DO NOTHING).
async fn ensure_profile(tx: &mut sqlx::PgConnection, id: u64, wanted: &str) -> Result<(), sqlx::Error> {
    let long = format!("{}{}", sim_platform::accounts::GUEST_PREFIX, sim_platform::accounts::friend_code(id).replace('-', ""));
    let names = [wanted.to_string(), long.clone()].into_iter().chain((2..100).map(|i| format!("{long}{i}")));
    for name in names {
        sqlx::query("INSERT INTO player_profiles (user_id, display_name, name_key) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(id as i64)
            .bind(&name)
            .bind(name_key(&name))
            .execute(&mut *tx)
            .await?;
        let exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM player_profiles WHERE user_id = $1")
            .bind(id as i64)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_some() {
            return Ok(());
        }
    }
    Err(sqlx::Error::Protocol(format!("could not create a profile for {id}")))
}

impl Store {
    /// Opens the connection pool. 10–20 connections are enough for a small server: every
    /// PostgreSQL connection is a separate process, and more of them just eat memory.
    pub async fn connect(url: &str, pool_size: u32) -> Result<Store, sqlx::Error> {
        Self::connect_with(url.parse()?, pool_size).await
    }

    pub async fn connect_with(options: sqlx::postgres::PgConnectOptions, pool_size: u32) -> Result<Store, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(pool_size)
            .min_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(600))
            .connect_with(options)
            .await?;
        Ok(Store { pool, cache: Mutex::new(Cache::default()) })
    }

    pub async fn migrate(&self) -> Result<(), sqlx::migrate::MigrateError> {
        sqlx::migrate!("./migrations").run(&self.pool).await
    }

    pub async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }

    // --- accounts and sessions ---

    /// Creates a password account. If `guest` is given (the lobby's guest account), the password is linked to that ID.
    pub async fn register(
        &self,
        username: &str,
        password_hash: &str,
        guest: Option<(u64, String)>,
    ) -> Result<u64, StoreError> {
        let mut tx = self.pool.begin().await?;
        let (id, name) = match guest {
            Some((id, name)) => {
                sqlx::query("INSERT INTO users (id) VALUES ($1) ON CONFLICT (id) DO NOTHING")
                    .bind(id as i64)
                    .execute(&mut *tx)
                    .await?;
                let linked = sqlx::query(
                    "UPDATE users SET username = $2, password_hash = $3 WHERE id = $1 AND password_hash IS NULL",
                )
                .bind(id as i64)
                .bind(username)
                .bind(password_hash)
                .execute(&mut *tx)
                .await
                .map_err(|e| if unique_violation(&e) { StoreError::UsernameTaken } else { StoreError::Db(e) })?;
                if linked.rows_affected() == 0 {
                    return Err(StoreError::GuestAlreadyLinked);
                }
                (id, name)
            }
            None => {
                let id = loop {
                    let r = u64::from_le_bytes(crate::secret::random_bytes::<8>());
                    let id = rules::GUEST_ID_LIMIT + r % (rules::USER_ID_LIMIT - rules::GUEST_ID_LIMIT);
                    let inserted = sqlx::query(
                        "INSERT INTO users (id, username, password_hash) VALUES ($1, $2, $3) ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(id as i64)
                    .bind(username)
                    .bind(password_hash)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| if unique_violation(&e) { StoreError::UsernameTaken } else { StoreError::Db(e) })?;
                    if inserted.rows_affected() == 1 {
                        break id;
                    }
                };
                (id, username.to_string())
            }
        };
        ensure_profile(&mut tx, id, &name).await?;
        // If the guest account was first created by a match as "Guest XXXX", it takes its lobby name (if free).
        sqlx::query(
            "UPDATE player_profiles SET display_name = $2, name_key = $3 WHERE user_id = $1 AND display_name <> $2
             AND NOT EXISTS (SELECT 1 FROM player_profiles WHERE name_key = $3 AND user_id <> $1)",
        )
        .bind(id as i64)
        .bind(&name)
        .bind(name_key(&name))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// `(ID, password hash)` for a username.
    pub async fn login_lookup(&self, username: &str) -> Result<Option<(u64, String)>, StoreError> {
        let row = sqlx::query("SELECT id, password_hash FROM users WHERE lower(username) = lower($1)")
            .bind(username)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| (r.get::<i64, _>(0) as u64, r.get::<String, _>(1))))
    }

    pub async fn create_session(&self, user: u64, token_hash: &[u8; 32], ip: &str, agent: &str) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO sessions (user_id, token_hash, expires_at, ip, user_agent)
             VALUES ($1, $2, now() + make_interval(days => $3), $4, $5)",
        )
        .bind(user as i64)
        .bind(&token_hash[..])
        .bind(SESSION_DAYS)
        .bind(ip)
        .bind(agent.chars().take(200).collect::<String>())
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE users SET last_login_at = now() WHERE id = $1").bind(user as i64).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Owner of the token; `None` for an expired or revoked session.
    pub async fn session_user(&self, token_hash: &[u8; 32]) -> Result<Option<u64>, StoreError> {
        if let Some((user, at)) = self.cache.lock().unwrap().sessions.get(token_hash) {
            if at.elapsed() < SESSION_CACHE {
                return Ok(Some(*user));
            }
        }
        let user: Option<i64> = sqlx::query_scalar(
            "UPDATE sessions SET last_seen_at = now()
             WHERE token_hash = $1 AND revoked_at IS NULL AND expires_at > now() RETURNING user_id",
        )
        .bind(&token_hash[..])
        .fetch_optional(&self.pool)
        .await?;
        let mut cache = self.cache.lock().unwrap();
        match user {
            Some(u) => {
                if cache.sessions.len() > 100_000 {
                    cache.sessions.clear();
                }
                cache.sessions.insert(*token_hash, (u as u64, Instant::now()));
                Ok(Some(u as u64))
            }
            None => {
                cache.sessions.remove(token_hash);
                Ok(None)
            }
        }
    }

    pub async fn revoke_session(&self, token_hash: &[u8; 32]) -> Result<(), StoreError> {
        self.cache.lock().unwrap().sessions.remove(token_hash);
        sqlx::query("UPDATE sessions SET revoked_at = now() WHERE token_hash = $1 AND revoked_at IS NULL")
            .bind(&token_hash[..])
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Revokes all of a user's sessions (on ban or password change).
    pub async fn revoke_all_sessions(&self, user: u64) -> Result<(), StoreError> {
        self.cache.lock().unwrap().sessions.retain(|_, (u, _)| *u != user);
        sqlx::query("UPDATE sessions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(user as i64)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes expired sessions (once a day).
    pub async fn purge_sessions(&self) -> Result<u64, StoreError> {
        let r = sqlx::query("DELETE FROM sessions WHERE expires_at < now() - interval '7 days' OR revoked_at < now() - interval '7 days'")
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    // --- sanctions ---

    pub async fn active_sanction(&self, user: u64, kinds: &[&str]) -> Result<Option<Sanction>, StoreError> {
        let kinds: Vec<String> = kinds.iter().map(|k| k.to_string()).collect();
        let row = sqlx::query(
            "SELECT kind, reason, extract(epoch FROM expires_at)::bigint FROM sanctions
             WHERE user_id = $1 AND kind = ANY($2) AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())
             ORDER BY expires_at DESC NULLS FIRST LIMIT 1",
        )
        .bind(user as i64)
        .bind(&kinds)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| Sanction { kind: r.get(0), reason: r.get(1), expires: r.get(2) }))
    }

    /// Currently banned players (they cannot enter the lobby either).
    pub async fn banned_players(&self) -> Result<Vec<u64>, StoreError> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT user_id FROM sanctions WHERE kind = 'ban'
             AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()) ORDER BY user_id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(ids.into_iter().map(|i| i as u64).collect())
    }

    /// Players currently barred from matches (ban or matchmaking sanction); the lobby polls this.
    pub async fn blocked_players(&self) -> Result<Vec<u64>, StoreError> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT user_id FROM sanctions WHERE kind IN ('ban', 'matchmaking')
             AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now()) ORDER BY user_id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(ids.into_iter().map(|i| i as u64).collect())
    }

    pub async fn sanction(&self, user: u64, kind: &str, hours: i64, reason: &str, by: &str) -> Result<i64, StoreError> {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO sanctions (user_id, kind, reason, issued_by, expires_at)
             VALUES ($1, $2, $3, $4, CASE WHEN $5 > 0 THEN now() + make_interval(hours => $5::int) END) RETURNING id",
        )
        .bind(user as i64)
        .bind(kind)
        .bind(reason)
        .bind(by)
        .bind(hours)
        .fetch_one(&self.pool)
        .await?;
        if kind == "ban" {
            self.revoke_all_sessions(user).await?;
            sqlx::query("DELETE FROM leaderboards WHERE user_id = $1").bind(user as i64).execute(&self.pool).await?;
            self.cache.lock().unwrap().boards.clear();
        }
        Ok(id)
    }

    pub async fn lift_sanctions(&self, user: u64) -> Result<u64, StoreError> {
        let r = sqlx::query("UPDATE sanctions SET revoked_at = now() WHERE user_id = $1 AND revoked_at IS NULL")
            .bind(user as i64)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected())
    }

    // --- inventory and transactions ---

    /// Grants or removes (negative quantity) an item and logs the transaction, atomically.
    pub async fn grant(&self, user: u64, item: &str, quantity: i32, kind: &str) -> Result<i32, StoreError> {
        if !item.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b)) || item.is_empty() {
            return Err(StoreError::Invalid("item"));
        }
        let mut tx = self.pool.begin().await?;
        let total: i32 = sqlx::query_scalar(
            "INSERT INTO inventory (user_id, item_id, quantity) VALUES ($1, $2, GREATEST($3, 0))
             ON CONFLICT (user_id, item_id) DO UPDATE SET quantity = inventory.quantity + $3 RETURNING quantity",
        )
        .bind(user as i64)
        .bind(item)
        .bind(quantity)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(d) if d.code().as_deref() == Some("23514") => StoreError::Invalid("quantity"),
            _ => StoreError::Db(e),
        })?;
        sqlx::query("INSERT INTO transactions (user_id, kind, item_id, quantity, status) VALUES ($1, $2, $3, $4, 'completed')")
            .bind(user as i64)
            .bind(kind)
            .bind(item)
            .bind(quantity)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(total)
    }

    // --- profile, stats, history ---

    pub async fn profile(&self, user: u64) -> Result<Option<Value>, StoreError> {
        let Some(p) = sqlx::query(
            "SELECT u.id, u.username, p.display_name, p.level, p.xp, extract(epoch FROM u.created_at)::bigint
             FROM users u JOIN player_profiles p ON p.user_id = u.id WHERE u.id = $1",
        )
        .bind(user as i64)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let level: i32 = p.get(3);
        let stats = sqlx::query(
            "SELECT game, matches, wins, losses, draws, total_score, best_score, rating FROM player_stats
             WHERE user_id = $1 ORDER BY game",
        )
        .bind(user as i64)
        .fetch_all(&self.pool)
        .await?;
        let stats: Vec<Value> = stats
            .iter()
            .map(|s| {
                json!({
                    "game": s.get::<String, _>(0), "matches": s.get::<i32, _>(1), "wins": s.get::<i32, _>(2),
                    "losses": s.get::<i32, _>(3), "draws": s.get::<i32, _>(4), "total_score": s.get::<i64, _>(5),
                    "best_score": s.get::<Option<i64>, _>(6), "rating": s.get::<i32, _>(7),
                })
            })
            .collect();
        Ok(Some(json!({
            "id": p.get::<i64, _>(0),
            "username": p.get::<Option<String>, _>(1),
            "display_name": p.get::<String, _>(2),
            "level": level,
            "xp": p.get::<i64, _>(4),
            "next_level_xp": rules::xp_for_level(level + 1),
            "created": p.get::<i64, _>(5),
            "stats": stats,
        })))
    }

    pub async fn inventory(&self, user: u64) -> Result<Vec<Value>, StoreError> {
        let rows = sqlx::query("SELECT item_id, quantity FROM inventory WHERE user_id = $1 AND quantity > 0 ORDER BY item_id")
            .bind(user as i64)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.iter().map(|r| json!({"item": r.get::<String, _>(0), "quantity": r.get::<i32, _>(1)})).collect())
    }

    pub async fn set_display_name(&self, user: u64, name: &str) -> Result<(), StoreError> {
        let name = sim_platform::accounts::clean_name(name).ok_or(StoreError::Invalid("display_name"))?;
        sqlx::query("UPDATE player_profiles SET display_name = $2, name_key = $3, updated_at = now() WHERE user_id = $1")
            .bind(user as i64)
            .bind(&name)
            .bind(name_key(&name))
            .execute(&self.pool)
            .await
            .map_err(|e| if unique_violation(&e) { StoreError::NameTaken } else { StoreError::Db(e) })?;
        self.cache.lock().unwrap().boards.clear();
        Ok(())
    }

    /// Owner of a player name (case and surrounding whitespace are ignored).
    pub async fn find_by_name(&self, name: &str) -> Result<Option<u64>, StoreError> {
        let id: Option<i64> = sqlx::query_scalar("SELECT user_id FROM player_profiles WHERE name_key = $1")
            .bind(name_key(name))
            .fetch_optional(&self.pool)
            .await?;
        Ok(id.map(|i| i as u64))
    }

    /// Players whose name resembles the query, as (ID, name): exact match, then prefix, then
    /// substring, then similar spelling (pg_trgm similarity ≥ 0.3); the caller and banned players
    /// are excluded. The order matches `sim_platform::accounts::search_rank`. Returns an empty
    /// list if the query does not pass `search_key`.
    pub async fn search_players(&self, from: u64, query: &str, limit: i64) -> Result<Vec<(u64, String)>, StoreError> {
        let Some(key) = sim_platform::accounts::search_key(query) else { return Ok(Vec::new()) };
        let escaped = key.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let rows = sqlx::query(
            "SELECT p.user_id, p.display_name FROM player_profiles p
             WHERE p.user_id <> $1
               AND (p.name_key LIKE $3 ESCAPE '\\' OR public.similarity(p.name_key, $2) >= 0.3)
               AND NOT EXISTS (SELECT 1 FROM sanctions s WHERE s.user_id = p.user_id AND s.kind = 'ban'
                               AND s.revoked_at IS NULL AND (s.expires_at IS NULL OR s.expires_at > now()))
             ORDER BY p.name_key = $2 DESC, p.name_key LIKE $4 ESCAPE '\\' DESC, p.name_key LIKE $3 ESCAPE '\\' DESC,
                      public.similarity(p.name_key, $2) DESC, octet_length(p.display_name), p.display_name
             LIMIT $5",
        )
        .bind(from as i64)
        .bind(&key)
        .bind(format!("%{escaped}%"))
        .bind(format!("{escaped}%"))
        .bind(limit.clamp(1, 50))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| (r.get::<i64, _>(0) as u64, r.get::<String, _>(1))).collect())
    }

    pub async fn matches(&self, user: u64, limit: i64) -> Result<Vec<Value>, StoreError> {
        let rows = sqlx::query(
            "SELECT m.id, m.game, m.server, extract(epoch FROM m.finished_at)::bigint, m.player_count,
                    mp.score, mp.placement, mp.outcome, mp.rating_after - mp.rating_before, mp.xp_gained
             FROM match_players mp JOIN match_history m ON m.id = mp.match_id
             WHERE mp.user_id = $1 ORDER BY m.id DESC LIMIT $2",
        )
        .bind(user as i64)
        .bind(limit.clamp(1, 100))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                json!({
                    "match": r.get::<i64, _>(0), "game": r.get::<String, _>(1), "server": r.get::<String, _>(2),
                    "finished": r.get::<i64, _>(3), "players": r.get::<i16, _>(4), "score": r.get::<i64, _>(5),
                    "placement": r.get::<i16, _>(6), "outcome": r.get::<String, _>(7),
                    "rating_change": r.get::<i32, _>(8), "xp": r.get::<i32, _>(9),
                })
            })
            .collect())
    }

    /// A leaderboard; cached in memory briefly.
    pub async fn leaderboard(&self, board: &str, limit: i64) -> Result<Value, StoreError> {
        let limit = limit.clamp(1, 100);
        let key = (board.to_string(), limit);
        if let Some((v, at)) = self.cache.lock().unwrap().boards.get(&key) {
            if at.elapsed() < BOARD_CACHE {
                return Ok(v.clone());
            }
        }
        let rows = sqlx::query(
            "SELECT l.user_id, p.display_name, l.score FROM leaderboards l
             JOIN player_profiles p ON p.user_id = l.user_id
             WHERE l.board = $1 ORDER BY l.score DESC, l.user_id LIMIT $2",
        )
        .bind(board)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let entries: Vec<Value> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                json!({"rank": i + 1, "id": r.get::<i64, _>(0), "name": r.get::<String, _>(1), "score": r.get::<i64, _>(2)})
            })
            .collect();
        let value = json!({ "board": board, "entries": entries });
        let mut cache = self.cache.lock().unwrap();
        if cache.boards.len() > 1000 {
            cache.boards.clear();
        }
        cache.boards.insert(key, (value.clone(), Instant::now()));
        Ok(value)
    }

    // --- friends ---

    pub async fn friends(&self, user: u64) -> Result<Vec<Value>, StoreError> {
        let rows = sqlx::query(
            "SELECT CASE WHEN f.requester_id = $1 THEN f.addressee_id ELSE f.requester_id END AS other,
                    f.status, f.requester_id = $1 AS outgoing, p.display_name, p.level
             FROM friendships f
             JOIN player_profiles p ON p.user_id = CASE WHEN f.requester_id = $1 THEN f.addressee_id ELSE f.requester_id END
             WHERE f.requester_id = $1 OR f.addressee_id = $1 ORDER BY f.status, p.display_name",
        )
        .bind(user as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let status: String = r.get(1);
                let outgoing: bool = r.get(2);
                json!({
                    "id": r.get::<i64, _>(0), "name": r.get::<String, _>(3), "level": r.get::<i32, _>(4),
                    "status": if status == "accepted" { "friend" } else if outgoing { "outgoing" } else { "incoming" },
                })
            })
            .collect())
    }

    /// Sends a friend request, or accepts if the other side already sent one. Same rules as
    /// the lobby's request (`guest_request`).
    pub async fn befriend(&self, me: u64, other: u64) -> Result<&'static str, StoreError> {
        match self.guest_request(me, other).await? {
            Social::RequestSent => Ok("request_sent"),
            Social::BecameFriends => Ok("became_friends"),
            Social::AlreadyFriends => Ok("already_friends"),
            Social::Yourself => Err(StoreError::Invalid("yourself")),
            Social::NotFound => Err(StoreError::Invalid("not_found")),
            _ => Err(StoreError::Invalid("full")),
        }
    }

    pub async fn unfriend(&self, me: u64, other: u64) -> Result<bool, StoreError> {
        let r = sqlx::query(
            "DELETE FROM friendships WHERE (requester_id = $1 AND addressee_id = $2) OR (requester_id = $2 AND addressee_id = $1)",
        )
        .bind(me as i64)
        .bind(other as i64)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() > 0)
    }

    // --- the lobby's guest accounts (internal endpoint) ---
    //
    // The rules match `sim_platform::accounts::Accounts` (the lobby's old file store): names
    // are unique (case-insensitive), relations are stored by ID, and the limits are
    // `MAX_FRIENDS` / `MAX_INCOMING` / `MAX_OUTGOING`. Friendship operations lock both players'
    // `users` rows in ID order: concurrent requests for the same pair (two lobbies, or lobby +
    // API) are serialized and the limits are never exceeded.

    /// Guest login: the account for a key hash and whether it is banned. If there is no account
    /// and `create` is set, one is created with a "Guest XXXX" name.
    pub async fn guest_login(&self, hash: &[u8; 32], create: bool) -> Result<Option<(u64, bool)>, StoreError> {
        match self.guest_login_named(hash, create, None).await? {
            GuestLogin::Player(id, banned) => Ok(Some((id, banned))),
            _ => Ok(None),
        }
    }

    /// Guest login; creates the account if it does not exist and `create` is set. If `name` is
    /// given, the new account gets exactly that name: `NameTaken` if taken, `InvalidName` if
    /// invalid (no account is created).
    pub async fn guest_login_named(&self, hash: &[u8; 32], create: bool, name: Option<&str>) -> Result<GuestLogin, StoreError> {
        let found: Option<i64> =
            sqlx::query_scalar("UPDATE users SET last_login_at = now() WHERE guest_secret_hash = $1 RETURNING id")
                .bind(&hash[..])
                .fetch_optional(&self.pool)
                .await?;
        let chosen = match name.map(sim_platform::accounts::clean_name) {
            None => None,
            Some(None) => return Ok(GuestLogin::InvalidName),
            Some(Some(n)) => Some(n),
        };
        let id = match found {
            Some(id) => id as u64,
            None if !create => return Ok(GuestLogin::NotFound),
            None => {
                let mut tx = self.pool.begin().await?;
                let id = loop {
                    let r = u64::from_le_bytes(crate::secret::random_bytes::<8>());
                    let id = 1 + r % (rules::GUEST_ID_LIMIT - 1);
                    let inserted: Option<i64> = sqlx::query_scalar(
                        "INSERT INTO users (id, guest_secret_hash, last_login_at) VALUES ($1, $2, now())
                         ON CONFLICT DO NOTHING RETURNING id",
                    )
                    .bind(id as i64)
                    .bind(&hash[..])
                    .fetch_optional(&mut *tx)
                    .await?;
                    if inserted.is_some() {
                        let Some(chosen) = &chosen else {
                            ensure_profile(&mut tx, id, &guest_name(id)).await?;
                            break id;
                        };
                        // The requested name is used verbatim; if someone else has it, no account is created.
                        let named = sqlx::query(
                            "INSERT INTO player_profiles (user_id, display_name, name_key) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                        )
                        .bind(id as i64)
                        .bind(chosen)
                        .bind(name_key(chosen))
                        .execute(&mut *tx)
                        .await?;
                        if named.rows_affected() == 0 {
                            tx.rollback().await?;
                            return Ok(GuestLogin::NameTaken);
                        }
                        self.cache.lock().unwrap().boards.clear();
                        break id;
                    }
                    // If another request (another lobby) just created an account for the same key, use it.
                    let existing: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE guest_secret_hash = $1")
                        .bind(&hash[..])
                        .fetch_optional(&mut *tx)
                        .await?;
                    if let Some(existing) = existing {
                        break existing as u64;
                    }
                };
                tx.commit().await?;
                id
            }
        };
        let banned = self.active_sanction(id, &["ban"]).await?.is_some();
        Ok(GuestLogin::Player(id, banned))
    }

    /// Deletes a player's account (at the player's request): profile, friendships, match
    /// records, inventory and sessions go with it (ON DELETE CASCADE). Players with an active
    /// sanction cannot delete. Returns the IDs of the account's friends and request
    /// counterparties (their views changed).
    pub async fn delete_guest(&self, id: u64) -> Result<(Social, Vec<u64>), StoreError> {
        if self.active_sanction(id, &["ban", "mute", "matchmaking"]).await?.is_some() {
            return Ok((Social::Sanctioned, Vec::new()));
        }
        let mut tx = self.pool.begin().await?;
        let others: Vec<i64> = sqlx::query_scalar(
            "SELECT CASE WHEN requester_id = $1 THEN addressee_id ELSE requester_id END FROM friendships
             WHERE requester_id = $1 OR addressee_id = $1",
        )
        .bind(id as i64)
        .fetch_all(&mut *tx)
        .await?;
        let deleted = sqlx::query("DELETE FROM users WHERE id = $1").bind(id as i64).execute(&mut *tx).await?;
        tx.commit().await?;
        if deleted.rows_affected() == 0 {
            return Ok((Social::NotFound, Vec::new()));
        }
        self.cache.lock().unwrap().boards.clear();
        Ok((Social::Ok, others.into_iter().map(|o| o as u64).collect()))
    }

    /// The guest account and name for a key hash (used when linking a password).
    pub async fn guest_by_hash(&self, hash: &[u8; 32]) -> Result<Option<(u64, String)>, StoreError> {
        let row = sqlx::query(
            "SELECT u.id, p.display_name FROM users u JOIN player_profiles p ON p.user_id = u.id WHERE u.guest_secret_hash = $1",
        )
        .bind(&hash[..])
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| (r.get::<i64, _>(0) as u64, r.get::<String, _>(1))))
    }

    /// The view the lobby shows players: name, friends, incoming and outgoing requests (with names).
    /// `{"id", "name", "friends": [{"id", "name"}], "incoming": [...], "outgoing": [...]}`
    pub async fn guest_views(&self, ids: &[u64]) -> Result<Vec<Value>, StoreError> {
        let ids: Vec<i64> = ids.iter().take(1000).map(|i| *i as i64).collect();
        let profiles = sqlx::query("SELECT user_id, display_name FROM player_profiles WHERE user_id = ANY($1)")
            .bind(&ids)
            .fetch_all(&self.pool)
            .await?;
        let mut views: HashMap<i64, (String, [Vec<Value>; 3])> =
            profiles.iter().map(|r| (r.get::<i64, _>(0), (r.get::<String, _>(1), Default::default()))).collect();
        let relations = sqlx::query(
            "SELECT f.requester_id, f.addressee_id, f.status = 'accepted', pr.display_name, pa.display_name
             FROM friendships f
             JOIN player_profiles pr ON pr.user_id = f.requester_id
             JOIN player_profiles pa ON pa.user_id = f.addressee_id
             WHERE f.requester_id = ANY($1) OR f.addressee_id = ANY($1)
             ORDER BY f.created_at, f.requester_id, f.addressee_id",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?;
        for r in &relations {
            let (from, to, accepted): (i64, i64, bool) = (r.get(0), r.get(1), r.get(2));
            let (from_name, to_name): (String, String) = (r.get(3), r.get(4));
            if let Some((_, lists)) = views.get_mut(&from) {
                lists[if accepted { 0 } else { 2 }].push(json!({"id": to, "name": to_name}));
            }
            if let Some((_, lists)) = views.get_mut(&to) {
                lists[if accepted { 0 } else { 1 }].push(json!({"id": from, "name": from_name}));
            }
        }
        Ok(ids
            .iter()
            .filter_map(|id| {
                let (name, [friends, incoming, outgoing]) = views.remove(id)?;
                Some(json!({"id": id, "name": name, "friends": friends, "incoming": incoming, "outgoing": outgoing}))
            })
            .collect())
    }

    /// Changes a player's name (from the lobby).
    pub async fn guest_set_name(&self, id: u64, name: &str) -> Result<Social, StoreError> {
        let Some(name) = sim_platform::accounts::clean_name(name) else { return Ok(Social::InvalidName) };
        let r = sqlx::query("UPDATE player_profiles SET display_name = $2, name_key = $3, updated_at = now() WHERE user_id = $1")
            .bind(id as i64)
            .bind(&name)
            .bind(name_key(&name))
            .execute(&self.pool)
            .await;
        match r {
            Ok(r) if r.rows_affected() == 0 => Ok(Social::NotFound),
            Ok(_) => {
                self.cache.lock().unwrap().boards.clear();
                Ok(Social::Ok)
            }
            Err(e) if unique_violation(&e) => Ok(Social::NameTaken),
            Err(e) => Err(e.into()),
        }
    }

    /// Locks both players' rows in ID order; true if both exist.
    async fn lock_pair(tx: &mut sqlx::PgConnection, a: u64, b: u64) -> Result<bool, sqlx::Error> {
        // FOR NO KEY UPDATE: does not block match recording's foreign key checks (KEY SHARE).
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE")
            .bind(vec![a as i64, b as i64])
            .fetch_all(&mut *tx)
            .await?;
        Ok(ids.len() == 2)
    }

    /// The pair's relation: (requester, accepted).
    async fn relation(tx: &mut sqlx::PgConnection, a: u64, b: u64) -> Result<Option<(u64, bool)>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT requester_id, status = 'accepted' FROM friendships
             WHERE LEAST(requester_id, addressee_id) = LEAST($1::bigint, $2::bigint)
               AND GREATEST(requester_id, addressee_id) = GREATEST($1::bigint, $2::bigint)",
        )
        .bind(a as i64)
        .bind(b as i64)
        .fetch_optional(&mut *tx)
        .await?;
        Ok(row.map(|r| (r.get::<i64, _>(0) as u64, r.get::<bool, _>(1))))
    }

    /// Counts of (friends, incoming requests, outgoing requests).
    async fn relation_counts(tx: &mut sqlx::PgConnection, id: u64) -> Result<(usize, usize, usize), sqlx::Error> {
        let r = sqlx::query(
            "SELECT count(*) FILTER (WHERE status = 'accepted'),
                    count(*) FILTER (WHERE status = 'pending' AND addressee_id = $1),
                    count(*) FILTER (WHERE status = 'pending' AND requester_id = $1)
             FROM friendships WHERE requester_id = $1 OR addressee_id = $1",
        )
        .bind(id as i64)
        .fetch_one(&mut *tx)
        .await?;
        Ok((r.get::<i64, _>(0) as usize, r.get::<i64, _>(1) as usize, r.get::<i64, _>(2) as usize))
    }

    /// `me` accepts `from`'s request (rows locked, request exists).
    async fn accept_locked(tx: &mut sqlx::PgConnection, me: u64, from: u64) -> Result<Social, sqlx::Error> {
        if Self::relation_counts(tx, me).await?.0 >= MAX_FRIENDS || Self::relation_counts(tx, from).await?.0 >= MAX_FRIENDS {
            return Ok(Social::Full);
        }
        sqlx::query("UPDATE friendships SET status = 'accepted', accepted_at = now() WHERE requester_id = $1 AND addressee_id = $2")
            .bind(from as i64)
            .bind(me as i64)
            .execute(&mut *tx)
            .await?;
        Ok(Social::BecameFriends)
    }

    /// `from` sends a friend request to `to`. If the other side already sent one, they become
    /// friends directly.
    pub async fn guest_request(&self, from: u64, to: u64) -> Result<Social, StoreError> {
        if from == to {
            return Ok(Social::Yourself);
        }
        let mut tx = self.pool.begin().await?;
        if !Self::lock_pair(&mut tx, from, to).await? {
            return Ok(Social::NotFound);
        }
        let outcome = match Self::relation(&mut tx, from, to).await? {
            Some((_, true)) => Social::AlreadyFriends,
            Some((requester, false)) if requester == to => Self::accept_locked(&mut tx, from, to).await?,
            Some(_) => Social::RequestSent,
            None => {
                let (friends, _, outgoing) = Self::relation_counts(&mut tx, from).await?;
                let (_, incoming, _) = Self::relation_counts(&mut tx, to).await?;
                if friends >= MAX_FRIENDS || outgoing >= MAX_OUTGOING || incoming >= MAX_INCOMING {
                    Social::Full
                } else {
                    sqlx::query("INSERT INTO friendships (requester_id, addressee_id, status) VALUES ($1, $2, 'pending')")
                        .bind(from as i64)
                        .bind(to as i64)
                        .execute(&mut *tx)
                        .await?;
                    Social::RequestSent
                }
            }
        };
        tx.commit().await?;
        Ok(outcome)
    }

    /// Friend request by player name; also returns the name owner's ID.
    pub async fn guest_request_by_name(&self, from: u64, name: &str) -> Result<(Social, Option<u64>), StoreError> {
        match self.find_by_name(name).await? {
            Some(to) => Ok((self.guest_request(from, to).await?, Some(to))),
            None => Ok((Social::NotFound, None)),
        }
    }

    /// `me` accepts the request from `from`.
    pub async fn guest_accept(&self, me: u64, from: u64) -> Result<Social, StoreError> {
        let mut tx = self.pool.begin().await?;
        if !Self::lock_pair(&mut tx, me, from).await? {
            return Ok(Social::NotFound);
        }
        let outcome = match Self::relation(&mut tx, me, from).await? {
            Some((_, true)) => Social::AlreadyFriends,
            Some((requester, false)) if requester == from => Self::accept_locked(&mut tx, me, from).await?,
            _ => Social::NotFound,
        };
        tx.commit().await?;
        Ok(outcome)
    }

    /// Deletes the friendship or a pending request in either direction (this is also how a request is declined).
    pub async fn guest_remove(&self, me: u64, other: u64) -> Result<Social, StoreError> {
        let exists: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE id = ANY($1)")
            .bind(vec![me as i64, other as i64])
            .fetch_one(&self.pool)
            .await?;
        if me == other || exists != 2 {
            return Ok(Social::NotFound);
        }
        Ok(if self.unfriend(me, other).await? { Social::Ok } else { Social::NotFound })
    }

    /// Imports the lobby's old account file (`sim_platform::accounts::Accounts`) in one
    /// transaction; idempotent (a second run changes nothing).
    ///
    /// - An account whose key is already registered is not created again; the file's ID is
    ///   mapped to that account (if the same device created accounts in two games' files, the
    ///   relations merge into one account).
    /// - If the ID was created by a match result but has no key (same guest), the key is added
    ///   to that row.
    /// - If the ID belongs to another key, the account gets a new random ID.
    /// - If the name belongs to another player, a guest name is assigned.
    pub async fn import_guests(
        &self,
        accounts: &[AccountRecord],
        friends: &[(u64, u64)],
        requests: &[(u64, u64)],
    ) -> Result<ImportReport, StoreError> {
        let mut report = ImportReport::default();
        let mut ids: HashMap<u64, u64> = HashMap::new();
        let mut tx = self.pool.begin().await?;
        for a in accounts {
            let known: Option<i64> = sqlx::query_scalar("SELECT id FROM users WHERE guest_secret_hash = $1")
                .bind(&a.secret_hash[..])
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(id) = known {
                ids.insert(a.id, id as u64);
                if id as u64 == a.id {
                    report.existing += 1;
                } else {
                    report.merged += 1;
                }
                continue;
            }
            let mut id = a.id;
            loop {
                let claimed: Option<i64> = sqlx::query_scalar(
                    "INSERT INTO users (id, guest_secret_hash, created_at) VALUES ($1, $2, to_timestamp($3))
                     ON CONFLICT (id) DO UPDATE SET guest_secret_hash = EXCLUDED.guest_secret_hash
                     WHERE users.guest_secret_hash IS NULL RETURNING id",
                )
                .bind(id as i64)
                .bind(&a.secret_hash[..])
                .bind(a.created_unix as f64)
                .fetch_optional(&mut *tx)
                .await?;
                if claimed.is_some() {
                    break;
                }
                id = 1 + u64::from_le_bytes(crate::secret::random_bytes::<8>()) % (rules::GUEST_ID_LIMIT - 1);
            }
            ids.insert(a.id, id);
            report.created += 1;
            ensure_profile(&mut tx, id, &a.name).await?;
            // A profile created by a match result as "Guest XXXX" takes its lobby name (if free).
            sqlx::query(
                "UPDATE player_profiles SET display_name = $2, name_key = $3 WHERE user_id = $1 AND display_name <> $2
                 AND NOT EXISTS (SELECT 1 FROM player_profiles WHERE name_key = $3 AND user_id <> $1)",
            )
            .bind(id as i64)
            .bind(&a.name)
            .bind(name_key(&a.name))
            .execute(&mut *tx)
            .await?;
            let name: String = sqlx::query_scalar("SELECT display_name FROM player_profiles WHERE user_id = $1")
                .bind(id as i64)
                .fetch_one(&mut *tx)
                .await?;
            if name != a.name {
                report.renamed += 1;
            }
        }
        let pair = |(a, b): &(u64, u64)| Some((*ids.get(a)?, *ids.get(b)?)).filter(|(a, b)| a != b);
        for (a, b) in friends.iter().filter_map(pair) {
            let inserted = sqlx::query(
                "INSERT INTO friendships (requester_id, addressee_id, status, accepted_at) VALUES ($1, $2, 'accepted', now())
                 ON CONFLICT DO NOTHING",
            )
            .bind(a as i64)
            .bind(b as i64)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            let upgraded = sqlx::query(
                "UPDATE friendships SET status = 'accepted', accepted_at = now() WHERE status = 'pending'
                 AND LEAST(requester_id, addressee_id) = LEAST($1::bigint, $2::bigint)
                 AND GREATEST(requester_id, addressee_id) = GREATEST($1::bigint, $2::bigint)",
            )
            .bind(a as i64)
            .bind(b as i64)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            report.friendships += usize::from(inserted + upgraded > 0);
        }
        for (a, b) in requests.iter().filter_map(pair) {
            let inserted = sqlx::query(
                "INSERT INTO friendships (requester_id, addressee_id, status) VALUES ($1, $2, 'pending') ON CONFLICT DO NOTHING",
            )
            .bind(a as i64)
            .bind(b as i64)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            report.requests += inserted as usize;
        }
        tx.commit().await?;
        self.cache.lock().unwrap().boards.clear();
        Ok(report)
    }

    // --- match results ---

    /// Records a verified match result in one transaction: history, stats, rating, experience,
    /// leaderboards. If the same signed result arrives again, nothing changes.
    pub async fn record_match(
        &self,
        server: &str,
        game: &str,
        result: &sim_net::MatchResult,
        signature: &str,
    ) -> Result<Recorded, StoreError> {
        // Slots without an ID (ticketless test matches) and a player's second slot are not counted.
        let mut seen = std::collections::HashSet::new();
        let players: Vec<(u64, i64)> =
            result.players.iter().copied().filter(|(id, _)| *id != 0 && seen.insert(*id)).collect();
        if players.iter().any(|(id, _)| *id >= rules::USER_ID_LIMIT) {
            return Err(StoreError::Invalid("player_id"));
        }
        let mut tx = self.pool.begin().await?;
        let match_id: Option<i64> = sqlx::query_scalar(
            "INSERT INTO match_history (server, game, server_match_id, tick, final_hash, signature, player_count)
             VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (signature) DO NOTHING RETURNING id",
        )
        .bind(server)
        .bind(game)
        .bind(result.match_id as i64)
        .bind(result.tick as i32)
        .bind(format!("{:032x}", result.final_hash))
        .bind(signature.trim().to_ascii_lowercase())
        .bind(players.len() as i16)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(match_id) = match_id else { return Ok(Recorded::Duplicate) };

        let mut ids: Vec<i64> = players.iter().map(|p| p.0 as i64).collect();
        ids.sort_unstable();
        for &id in &ids {
            sqlx::query("INSERT INTO users (id) VALUES ($1) ON CONFLICT (id) DO NOTHING").bind(id).execute(&mut *tx).await?;
            ensure_profile(&mut tx, id as u64, &guest_name(id as u64)).await?;
            sqlx::query("INSERT INTO player_stats (user_id, game) VALUES ($1, $2) ON CONFLICT (user_id, game) DO NOTHING")
                .bind(id)
                .bind(game)
                .execute(&mut *tx)
                .await?;
        }
        // Rows are locked in ID order so two concurrent match recordings cannot deadlock.
        let ratings: HashMap<i64, i32> = sqlx::query(
            "SELECT user_id, rating FROM player_stats WHERE game = $1 AND user_id = ANY($2) ORDER BY user_id FOR UPDATE",
        )
        .bind(game)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|r| (r.get::<i64, _>(0), r.get::<i32, _>(1)))
        .collect();
        let banned: Vec<i64> = sqlx::query_scalar(
            "SELECT user_id FROM sanctions WHERE user_id = ANY($1) AND kind = 'ban'
             AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())",
        )
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;

        let placed = rules::place(&players);
        let before: Vec<i32> = placed.iter().map(|p| ratings[&(p.user_id as i64)]).collect();
        let scores: Vec<i64> = placed.iter().map(|p| p.score).collect();
        let deltas = rules::rating_changes(&scores, &before);
        for (i, p) in placed.iter().enumerate() {
            let id = p.user_id as i64;
            let after = (before[i] + deltas[i]).max(0);
            let xp = rules::xp_for(p.outcome, placed.len());
            let wins: i32 = sqlx::query_scalar(
                "UPDATE player_stats SET matches = matches + 1, wins = wins + $3, losses = losses + $4, draws = draws + $5,
                    total_score = total_score + $6, best_score = GREATEST(COALESCE(best_score, $6), $6),
                    rating = $7, updated_at = now()
                 WHERE user_id = $1 AND game = $2 RETURNING wins",
            )
            .bind(id)
            .bind(game)
            .bind(i32::from(p.outcome == Outcome::Win))
            .bind(i32::from(p.outcome == Outcome::Loss))
            .bind(i32::from(p.outcome == Outcome::Draw))
            .bind(p.score)
            .bind(after)
            .fetch_one(&mut *tx)
            .await?;
            let total_xp: i64 = sqlx::query_scalar(
                "UPDATE player_profiles SET xp = xp + $2, updated_at = now() WHERE user_id = $1 RETURNING xp",
            )
            .bind(id)
            .bind(i64::from(xp))
            .fetch_one(&mut *tx)
            .await?;
            let level = rules::level_for(total_xp);
            sqlx::query("UPDATE player_profiles SET level = $2 WHERE user_id = $1 AND level <> $2")
                .bind(id)
                .bind(level)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "INSERT INTO match_players (match_id, user_id, slot, score, placement, outcome, rating_before, rating_after, xp_gained)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            )
            .bind(match_id)
            .bind(id)
            .bind(i16::from(p.slot))
            .bind(p.score)
            .bind(p.placement as i16)
            .bind(p.outcome.as_str())
            .bind(before[i])
            .bind(after)
            .bind(xp)
            .execute(&mut *tx)
            .await?;
            if !banned.contains(&id) && placed.len() >= 2 {
                for (board, score) in
                    [(format!("{game}:rating"), i64::from(after)), (format!("{game}:wins"), i64::from(wins)), ("all:level".to_string(), total_xp)]
                {
                    sqlx::query(
                        "INSERT INTO leaderboards (board, user_id, score) VALUES ($1, $2, $3)
                         ON CONFLICT (board, user_id) DO UPDATE SET score = $3, updated_at = now()",
                    )
                    .bind(board)
                    .bind(id)
                    .bind(score)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        self.cache.lock().unwrap().boards.clear();
        Ok(Recorded::New(match_id))
    }

    /// Table row counts, for backup verification.
    pub async fn row_counts(&self) -> Result<Vec<(String, i64)>, StoreError> {
        let mut out = Vec::new();
        for table in [
            "users", "player_profiles", "sessions", "inventory", "player_stats", "match_history", "match_players",
            "friendships", "leaderboards", "sanctions", "transactions",
        ] {
            let n: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}")).fetch_one(&self.pool).await?;
            out.push((table.to_string(), n));
        }
        Ok(out)
    }
}
