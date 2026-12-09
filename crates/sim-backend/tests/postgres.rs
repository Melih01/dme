//! End-to-end tests against a real PostgreSQL. Skipped if `DATABASE_URL` is not set.
//!
//!   DATABASE_URL=postgres://user:password@127.0.0.1/database cargo test -p sim-backend --test postgres
//!
//! Each run creates its own schema (`dme_test_<pid>`) and drops it at the end; other data in
//! the database is left untouched.

use sim_backend::secret;
use sim_backend::store::{ImportReport, Recorded, Store, StoreError};
use sim_platform::accounts::{secret_hash, Accounts, Outcome, MAX_INCOMING};
use sqlx::postgres::PgConnectOptions;

async fn store(test: &str) -> Option<(Store, String, PgConnectOptions)> {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL not set; PostgreSQL test skipped");
        return None;
    };
    let base: PgConnectOptions = url.parse().unwrap();
    let schema = format!("dme_test_{}_{test}", std::process::id());
    let admin = Store::connect_with(base.clone(), 1).await.unwrap();
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).execute(&admin.pool).await.unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}")).execute(&admin.pool).await.unwrap();
    admin.pool.close().await;
    let store = Store::connect_with(base.clone().options([("search_path", schema.as_str())]), 4).await.unwrap();
    store.migrate().await.unwrap();
    Some((store, schema, base))
}

fn signed(match_id: u64, players: Vec<(u64, i64)>, key: &[u8; 32]) -> (sim_net::MatchResult, String) {
    let r = sim_net::MatchResult { match_id, tick: 3600, final_hash: 0x1234_5678 + u128::from(match_id), players };
    let sig = r.signature(key);
    (r, sig)
}

#[tokio::test]
async fn accounts_matches_friends_and_sanctions() {
    let Some((s, schema, base)) = store("accounts").await else { return };
    let key = [9u8; 32];

    // Registration, duplicate username, login hash.
    let phc = secret::hash_password("correct horse battery staple");
    let alice = s.register("Alice", &phc, None).await.unwrap();
    assert!((sim_backend::rules::GUEST_ID_LIMIT..sim_backend::rules::USER_ID_LIMIT).contains(&alice));
    assert!(matches!(s.register("alice", &phc, None).await, Err(StoreError::UsernameTaken)));
    let (id, stored) = s.login_lookup("ALICE").await.unwrap().unwrap();
    assert_eq!(id, alice);
    assert!(secret::verify_password("correct horse battery staple", &stored));

    // Session: created, found, and not found once revoked.
    let (token, hash) = secret::new_token();
    s.create_session(alice, &hash, "203.0.113.9", "test").await.unwrap();
    assert_eq!(s.session_user(&secret::token_hash(&token).unwrap()).await.unwrap(), Some(alice));
    s.revoke_session(&hash).await.unwrap();
    assert_eq!(s.session_user(&hash).await.unwrap(), None);

    // Match result: two guests + Alice. A second submission changes nothing.
    let (r, sig) = signed(1, vec![(11, 5), (12, 2), (alice, 9)], &key);
    let Recorded::New(m) = s.record_match("server-1", "mygame", &r, &sig).await.unwrap() else { panic!() };
    assert_eq!(s.record_match("server-1", "mygame", &r, &sig).await.unwrap(), Recorded::Duplicate);
    let p = s.profile(alice).await.unwrap().unwrap();
    assert_eq!(p["stats"][0]["wins"], 1);
    assert_eq!(p["stats"][0]["matches"], 1);
    assert!(p["stats"][0]["rating"].as_i64().unwrap() > 1000);
    assert_eq!(p["xp"], 100);
    assert_eq!(p["level"], 2);
    let guest = s.profile(11).await.unwrap().unwrap();
    assert!(guest["display_name"].as_str().unwrap().starts_with("Guest "));
    assert_eq!(guest["stats"][0]["losses"], 1);
    let history = s.matches(alice, 10).await.unwrap();
    assert_eq!((history.len(), history[0]["match"].as_i64()), (1, Some(m)));
    let board = s.leaderboard("mygame:rating", 10).await.unwrap();
    assert_eq!(board["entries"][0]["id"].as_u64(), Some(alice));
    assert_eq!(board["entries"].as_array().unwrap().len(), 3);

    // Player names are unique; friends are added by name, the relation is kept by ID.
    s.set_display_name(11, "Zoë").await.unwrap();
    assert!(matches!(s.set_display_name(12, "zoë").await, Err(StoreError::NameTaken)));
    assert_eq!(s.find_by_name(" ZOË ").await.unwrap(), Some(11));
    assert_eq!(s.befriend(alice, 11).await.unwrap(), "request_sent");
    assert_eq!(s.befriend(alice, 11).await.unwrap(), "request_sent");
    assert_eq!(s.friends(11).await.unwrap()[0]["status"], "incoming");
    assert_eq!(s.befriend(11, alice).await.unwrap(), "became_friends");
    s.set_display_name(11, "Raven").await.unwrap();
    let f = s.friends(alice).await.unwrap();
    assert_eq!((f[0]["status"].as_str(), f[0]["name"].as_str()), (Some("friend"), Some("Raven")));
    assert!(s.unfriend(11, alice).await.unwrap());
    assert!(s.friends(alice).await.unwrap().is_empty());

    // Linking a password to a guest account: the ID and stats are kept.
    let linked = s.register("Raven_1", &phc, Some((12, "Raven".into()))).await.unwrap();
    assert_eq!(linked, 12);
    assert!(matches!(s.register("Other", &phc, Some((12, "x".into()))).await, Err(StoreError::GuestAlreadyLinked)));
    assert_eq!(s.profile(12).await.unwrap().unwrap()["stats"][0]["matches"], 1);

    // Ban: removed from the leaderboard, added to the blocked list; removed from it when lifted.
    s.sanction(alice, "ban", 24, "cheating", "test").await.unwrap();
    assert!(s.active_sanction(alice, &["ban"]).await.unwrap().is_some());
    assert_eq!(s.blocked_players().await.unwrap(), vec![alice]);
    let board = s.leaderboard("mygame:rating", 10).await.unwrap();
    assert!(board["entries"].as_array().unwrap().iter().all(|e| e["id"].as_u64() != Some(alice)));
    let names = |v: Vec<(u64, String)>| v.into_iter().map(|(_, n)| n).collect::<Vec<_>>();
    assert!(s.search_players(11, "alic", 10).await.unwrap().is_empty(), "banned players do not appear in search");
    assert_eq!(s.lift_sanctions(alice).await.unwrap(), 1);
    assert!(s.blocked_players().await.unwrap().is_empty());

    // Player search: name fragments and similar spellings are found; the caller does not see
    // themselves; LIKE wildcards are matched literally.
    assert_eq!(names(s.search_players(11, "alic", 10).await.unwrap()), vec!["Alice"]);
    assert_eq!(names(s.search_players(11, "ALCE", 10).await.unwrap()), vec!["Alice"]);
    assert_eq!(names(s.search_players(11, "AL\u{130}CE", 10).await.unwrap()), vec!["Alice"]);
    assert_eq!(names(s.search_players(alice, "ave", 10).await.unwrap()), vec!["Raven"]);
    assert!(s.search_players(alice, "alice", 10).await.unwrap().is_empty());
    assert!(s.search_players(alice, "%%", 10).await.unwrap().is_empty());
    assert!(s.search_players(alice, "r", 10).await.unwrap().is_empty(), "single letters are not searched");

    // Inventory and transaction log; cannot go negative.
    assert_eq!(s.grant(alice, "skin.red", 2, "grant").await.unwrap(), 2);
    assert_eq!(s.grant(alice, "skin.red", -1, "refund").await.unwrap(), 1);
    assert!(matches!(s.grant(alice, "skin.red", -5, "refund").await, Err(StoreError::Invalid("quantity"))));
    assert!(matches!(s.grant(alice, "Bad Item", 1, "grant").await, Err(StoreError::Invalid("item"))));
    assert_eq!(s.inventory(alice).await.unwrap()[0]["quantity"], 1);

    let counts = s.row_counts().await.unwrap();
    assert_eq!(counts.iter().find(|c| c.0 == "transactions").unwrap().1, 2);

    s.pool.close().await;
    let admin = Store::connect_with(base, 1).await.unwrap();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE")).execute(&admin.pool).await.unwrap();
}

/// Recording matches with the same players concurrently does not deadlock, and all are counted.
#[tokio::test]
async fn concurrent_match_results_do_not_deadlock() {
    let Some((s, schema, base)) = store("concurrent").await else { return };
    let s = std::sync::Arc::new(s);
    let key = [1u8; 32];
    let mut tasks = Vec::new();
    for i in 0..40u64 {
        let s = s.clone();
        tasks.push(tokio::spawn(async move {
            let players = if i % 2 == 0 { vec![(1, 3), (2, 1), (3, 2)] } else { vec![(3, 1), (2, 2), (1, 0)] };
            let (r, sig) = signed(100 + i, players, &key);
            s.record_match("server-1", "mygame", &r, &sig).await.unwrap()
        }));
    }
    for t in tasks {
        assert!(matches!(t.await.unwrap(), Recorded::New(_)));
    }
    for id in 1..=3 {
        assert_eq!(s.profile(id).await.unwrap().unwrap()["stats"][0]["matches"], 40);
    }
    s.pool.close().await;
    let admin = Store::connect_with(base, 1).await.unwrap();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE")).execute(&admin.pool).await.unwrap();
}

/// The lobby's guest accounts: login, name, request by name, accept, remove, limits, ban; import
/// of the old file (idempotent; the same device's accounts in two files are merged).
#[tokio::test]
async fn guest_accounts_and_file_import() {
    let Some((s, schema, base)) = store("guests").await else { return };
    let (h1, h2) = (secret_hash(&[1; 32]), secret_hash(&[2; 32]));
    assert_eq!(s.guest_login(&h1, false).await.unwrap(), None);
    let (a, banned) = s.guest_login(&h1, true).await.unwrap().unwrap();
    assert!(!banned && a > 0 && a < sim_backend::rules::GUEST_ID_LIMIT);
    assert_eq!(s.guest_login(&h1, true).await.unwrap(), Some((a, false)), "same key, same account");
    let (b, _) = s.guest_login(&h2, true).await.unwrap().unwrap();
    let views = s.guest_views(&[a, b]).await.unwrap();
    assert!(views[0]["name"].as_str().unwrap().starts_with("Guest "));
    assert_eq!(s.guest_by_hash(&h1).await.unwrap().map(|g| g.0), Some(a));

    assert_eq!(s.guest_set_name(a, "Zoë").await.unwrap(), Outcome::Ok);
    assert_eq!(s.guest_set_name(b, " ZOË ").await.unwrap(), Outcome::NameTaken);
    assert_eq!(s.guest_set_name(b, "").await.unwrap(), Outcome::InvalidName);
    assert_eq!(s.guest_set_name(a, "zoë").await.unwrap(), Outcome::Ok, "respelling one's own name");
    assert_eq!(s.guest_request(a, a).await.unwrap(), Outcome::Yourself);
    assert_eq!(s.guest_request(a, 999).await.unwrap(), Outcome::NotFound);
    assert_eq!(s.guest_request_by_name(b, "nobody").await.unwrap().0, Outcome::NotFound);
    assert_eq!(s.guest_request_by_name(b, " ZOË ").await.unwrap(), (Outcome::RequestSent, Some(a)));
    assert_eq!(s.guest_request(b, a).await.unwrap(), Outcome::RequestSent);
    let v = s.guest_views(&[a, b]).await.unwrap();
    assert_eq!((v[0]["incoming"][0]["id"].as_u64(), v[1]["outgoing"][0]["name"].as_str()), (Some(b), Some("zoë")));
    assert_eq!(s.guest_accept(b, a).await.unwrap(), Outcome::NotFound, "the requester cannot accept");
    assert_eq!(s.guest_accept(a, b).await.unwrap(), Outcome::BecameFriends);
    assert_eq!(s.guest_request(a, b).await.unwrap(), Outcome::AlreadyFriends);
    // The API's friend list comes from the same rows.
    assert_eq!(s.friends(a).await.unwrap()[0]["status"], "friend");
    assert_eq!(s.guest_remove(a, b).await.unwrap(), Outcome::Ok);
    assert_eq!(s.guest_remove(a, b).await.unwrap(), Outcome::NotFound);
    // Mutual requests become a friendship directly.
    assert_eq!(s.guest_request(a, b).await.unwrap(), Outcome::RequestSent);
    assert_eq!(s.guest_request(b, a).await.unwrap(), Outcome::BecameFriends);
    // Incoming request limit.
    for i in 0..MAX_INCOMING as u8 {
        let (x, _) = s.guest_login(&secret_hash(&[10 + i; 32]), true).await.unwrap().unwrap();
        assert_eq!(s.guest_request(x, b).await.unwrap(), Outcome::RequestSent);
    }
    let (late, _) = s.guest_login(&secret_hash(&[99; 32]), true).await.unwrap().unwrap();
    assert_eq!(s.guest_request(late, b).await.unwrap(), Outcome::Full);

    // Ban: reported at login and shown in the lobby's list; a matchmaking sanction only in "players".
    s.sanction(b, "ban", 0, "cheating", "test").await.unwrap();
    s.sanction(a, "matchmaking", 1, "quitting", "test").await.unwrap();
    assert_eq!(s.guest_login(&h2, false).await.unwrap(), Some((b, true)));
    assert_eq!(s.banned_players().await.unwrap(), vec![b]);
    let mut blocked = s.blocked_players().await.unwrap();
    blocked.sort_unstable();
    assert_eq!(blocked, { let mut v = vec![a, b]; v.sort_unstable(); v });

    // Old file: c (new), the same device's account a under another ID (merged), d with a taken name.
    let dir = std::env::temp_dir().join(format!("dme-import-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mygame-accounts.db");
    let mut rng = sim_math::Rng::new(3, 3);
    let (c, d, old_a) = {
        let mut file = Accounts::open(&path).unwrap();
        let c = file.login(&[50; 32], true, &mut rng, 1_700_000_000).unwrap();
        let d = file.login(&[51; 32], true, &mut rng, 1_700_000_000).unwrap();
        let old_a = file.login(&[1; 32], true, &mut rng, 1_700_000_000).unwrap();
        file.set_name(c, "Cem");
        file.set_name(d, "Zoë");
        file.request_friend(c, old_a);
        file.accept(old_a, c);
        file.request_friend(d, c);
        file.save().unwrap();
        (c, d, old_a)
    };
    assert_ne!(old_a, a);
    let file = Accounts::open(&path).unwrap();
    let (friends, requests) = file.relations();
    let report = s.import_guests(&file.records(), &friends, &requests).await.unwrap();
    assert_eq!(
        report,
        ImportReport { created: 2, existing: 0, merged: 1, renamed: 1, friendships: 1, requests: 1 }
    );
    assert_eq!(s.guest_login(&secret_hash(&[50; 32]), false).await.unwrap(), Some((c, false)));
    let v = s.guest_views(&[c, d]).await.unwrap();
    assert_eq!(v[0]["name"], "Cem");
    assert!(v[1]["name"].as_str().unwrap().starts_with("Guest "), "a taken name falls back to a guest name");
    assert_eq!(v[0]["friends"][0]["id"].as_u64(), Some(a), "mapped to the same device's account");
    assert_eq!(v[0]["incoming"][0]["id"].as_u64(), Some(d));
    let again = s.import_guests(&file.records(), &friends, &requests).await.unwrap();
    assert_eq!(again, ImportReport { created: 0, existing: 2, merged: 1, renamed: 0, friendships: 0, requests: 0 });
    std::fs::remove_dir_all(dir).ok();

    s.pool.close().await;
    let admin = Store::connect_with(base, 1).await.unwrap();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE")).execute(&admin.pool).await.unwrap();
}

/// Signing up with a chosen name (no account is created if it is taken) and a player deleting their account.
#[tokio::test]
async fn signup_with_a_name_and_account_deletion() {
    use sim_backend::store::GuestLogin;
    let Some((s, schema, base)) = store("signup").await else { return };
    let (h1, h2, h3) = (secret_hash(&[1; 32]), secret_hash(&[2; 32]), secret_hash(&[3; 32]));
    let GuestLogin::Player(a, false) = s.guest_login_named(&h1, true, Some("Alice")).await.unwrap() else { panic!() };
    assert_eq!(s.guest_views(&[a]).await.unwrap()[0]["name"], "Alice");
    assert_eq!(s.guest_login_named(&h2, true, Some(" AL\u{130}CE ")).await.unwrap(), GuestLogin::NameTaken);
    assert_eq!(s.guest_login_named(&h2, true, Some("")).await.unwrap(), GuestLogin::InvalidName);
    assert_eq!(s.guest_login_named(&h2, false, None).await.unwrap(), GuestLogin::NotFound, "no account was created with the taken name");
    let GuestLogin::Player(b, _) = s.guest_login_named(&h2, true, Some("Raven")).await.unwrap() else { panic!() };
    // The name is ignored for an existing account.
    assert_eq!(s.guest_login_named(&h1, true, Some("Other")).await.unwrap(), GuestLogin::Player(a, false));
    assert_eq!(s.guest_request(b, a).await.unwrap(), Outcome::RequestSent);
    assert_eq!(s.guest_accept(a, b).await.unwrap(), Outcome::BecameFriends);

    let GuestLogin::Player(c, _) = s.guest_login_named(&h3, true, Some("Sanctioned")).await.unwrap() else { panic!() };
    s.sanction(c, "matchmaking", 1, "test", "test").await.unwrap();
    assert_eq!(s.delete_guest(c).await.unwrap().0, Outcome::Sanctioned, "a sanctioned player cannot delete");

    let (outcome, others) = s.delete_guest(a).await.unwrap();
    assert_eq!((outcome, others), (Outcome::Ok, vec![b]));
    assert_eq!(s.guest_views(&[b]).await.unwrap()[0]["friends"], serde_json::json!([]));
    assert_eq!(s.guest_login_named(&h1, false, None).await.unwrap(), GuestLogin::NotFound);
    assert_eq!(s.delete_guest(a).await.unwrap().0, Outcome::NotFound);
    let GuestLogin::Player(d, _) = s.guest_login_named(&h1, true, Some("alice")).await.unwrap() else { panic!() };
    assert_ne!(d, a);
    s.pool.close().await;
    let admin = Store::connect_with(base, 1).await.unwrap();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE")).execute(&admin.pool).await.unwrap();
}
