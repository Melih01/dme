//! `dme-api`: backend server and admin commands.
//!
//! A game project ships this as a one-line binary:
//!
//! ```ignore
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     sim_backend::cli::main()
//! }
//! ```
//!
//! The database address is read from the `DATABASE_URL` environment variable
//! (e.g. `postgres://dme@localhost/dme?host=/var/run/postgresql`, a Unix socket; no password needed).
//!
//! ```text
//! dme-api serve [--listen 127.0.0.1:8081] [--internal 127.0.0.1:8082] [--pool 16]
//!               --server srv1:mygame=/var/lib/dme/mygame/srv [--server ...]
//! dme-api migrate
//! dme-api import-accounts <file>         imports the lobby's old account file (once;
//!                                        re-running changes nothing)
//! dme-api counts                         table row counts (backup verification)
//! dme-api ban <id> <hours|0> <reason>    0 hours: indefinite
//! dme-api mute|matchmaking <id> <hours|0> <reason>
//! dme-api unban <id>                     lifts all sanctions
//! dme-api grant <id> <item> <qty>        grants an item (negative: removes), logs a transaction
//! ```

use crate::api::{self, App, GameServer};
use crate::store::Store;
use std::collections::HashMap;
use std::net::SocketAddr;

fn values(name: &str) -> Vec<String> {
    let args: Vec<String> = std::env::args().collect();
    args.windows(2).filter(|w| w[0] == name).map(|w| w[1].clone()).collect()
}

fn value(name: &str, default: &str) -> String {
    values(name).pop().unwrap_or_else(|| default.to_string())
}

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(2)
}

/// Parses the process arguments and runs the requested command (default: `serve`).
pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("serve");
    let url = std::env::var("DATABASE_URL").unwrap_or_else(|_| fail("the DATABASE_URL environment variable is required"));
    let pool: u32 = value("--pool", "16").parse().unwrap_or_else(|_| fail("--pool must be a number"));
    let store = Store::connect(&url, if command == "serve" { pool } else { 2 }).await?;
    let id = |i: usize| -> u64 {
        args.get(i).and_then(|s| s.parse().ok()).unwrap_or_else(|| fail("player ID must be a number"))
    };
    match command {
        "migrate" => {
            store.migrate().await?;
            println!("schema up to date");
        }
        "counts" => {
            for (table, n) in store.row_counts().await? {
                println!("{table} {n}");
            }
        }
        "ban" | "mute" | "matchmaking" => {
            let hours: i64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or_else(|| fail("hours must be a number"));
            let reason = args.get(3..).map(|r| r.join(" ")).filter(|r| !r.is_empty()).unwrap_or_else(|| fail("a reason is required"));
            let by = std::env::var("USER").unwrap_or_else(|_| "admin".into());
            let n = store.sanction(id(1), command, hours, &reason, &by).await?;
            println!("sanction {n} issued");
        }
        "import-accounts" => {
            let file = args.get(1).unwrap_or_else(|| fail("an account file is required"));
            let path = std::path::Path::new(file);
            if !path.is_file() {
                fail(&format!("{file} not found"));
            }
            let accounts = sim_platform::accounts::Accounts::open(path)?;
            let (friends, requests) = accounts.relations();
            store.migrate().await?;
            let r = store.import_guests(&accounts.records(), &friends, &requests).await?;
            println!(
                "{file}: {} accounts ({} new, {} already imported, {} mapped to another ID, {} given a guest name), {} friendships, {} requests",
                accounts.len(),
                r.created,
                r.existing,
                r.merged,
                r.renamed,
                r.friendships,
                r.requests
            );
        }
        "unban" => println!("{} sanctions lifted", store.lift_sanctions(id(1)).await?),
        "grant" => {
            let item = args.get(2).unwrap_or_else(|| fail("an item is required"));
            let qty: i32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or_else(|| fail("quantity must be a number"));
            let total = store.grant(id(1), item, qty, if qty >= 0 { "grant" } else { "refund" }).await?;
            println!("{item}: {total}");
        }
        "serve" => serve(store).await?,
        other => fail(&format!("unknown command: {other}")),
    }
    Ok(())
}

async fn serve(store: Store) -> Result<(), Box<dyn std::error::Error>> {
    store.migrate().await?;
    let mut servers = HashMap::new();
    for spec in values("--server") {
        // name:game=identity_prefix
        let parsed = spec.split_once('=').and_then(|(head, prefix)| Some((head.split_once(':')?, prefix)));
        let Some(((name, game), prefix)) = parsed else { fail("--server must have the form name:game=/identity/prefix") };
        let key = crate::secret::server_key(std::path::Path::new(prefix))
            .unwrap_or_else(|e| fail(&format!("could not read {prefix}.key.der: {e}")));
        servers.insert(name.to_string(), GameServer { game: game.to_string(), key });
    }
    if servers.is_empty() {
        eprintln!("warning: no --server given; match results will not be accepted");
    }
    let listen: SocketAddr = value("--listen", "127.0.0.1:8081").parse().unwrap_or_else(|_| fail("--listen must be an address"));
    let internal: SocketAddr =
        value("--internal", "127.0.0.1:8082").parse().unwrap_or_else(|_| fail("--internal must be an address"));
    if !internal.ip().is_loopback() {
        fail("--internal must be a loopback address (match results are never accepted from outside)");
    }
    let names: Vec<&String> = servers.keys().collect();
    println!("dme-api: public {listen}, internal {internal}; game servers {names:?}");
    if !values("--accounts").is_empty() {
        eprintln!("warning: --accounts is no longer used; guest accounts live in PostgreSQL (dme-api import-accounts)");
    }
    let app = App::new(store, servers);

    // Expired sessions are deleted once a day.
    let cleaner = app.clone();
    tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_secs(86_400));
        loop {
            every.tick().await;
            match cleaner.store.purge_sessions().await {
                Ok(n) if n > 0 => println!("{n} old sessions deleted"),
                Ok(_) => {}
                Err(e) => eprintln!("session cleanup: {e}"),
            }
        }
    });

    let public = tokio::net::TcpListener::bind(listen).await?;
    let private = tokio::net::TcpListener::bind(internal).await?;
    let public_app = api::public_router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let private_app = api::internal_router(app.clone());
    let a = tokio::spawn(async move { axum::serve(public, public_app).with_graceful_shutdown(shutdown()).await });
    let b = tokio::spawn(async move { axum::serve(private, private_app).with_graceful_shutdown(shutdown()).await });
    a.await??;
    b.await??;
    app.store.pool.close().await;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await.ok();
}
