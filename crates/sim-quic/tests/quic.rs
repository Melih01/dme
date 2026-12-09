//! Real-time match and connection migration over the encrypted QUIC transport.

use sim_testkit::{bot_input, Arena};
use sim_core::SessionConfig;
use sim_net::{ClientConfig, ClientState, NetClient, NetServer, ServerConfig, Transport};
use sim_quic::{QuicClient, QuicServer, Server};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

fn server_config(players: u8) -> ServerConfig {
    ServerConfig {
        session: SessionConfig { seed: 77, players },
        checksum_interval: 30,
        timeout_ms: 4000,
        token_seed: 5,
        auth: None,
    }
}

#[test]
fn match_over_quic_survives_address_change() {
    let transport = QuicServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr: SocketAddr = transport.local_addr();
    let cert = transport.certificate().to_vec();
    let mut server: NetServer<Arena, QuicServer> = NetServer::new(transport, server_config(2));

    let handles: Vec<MigrateHandle> =
        (0..2).map(|_| MigrateHandle::new(QuicClient::connect(addr, &cert).unwrap())).collect();
    let mut clients: Vec<NetClient<Arena, Shared>> =
        handles.iter().map(|h| NetClient::new(h.transport(), Server, ClientConfig::default())).collect();
    let handle = &handles[1];
    let before = handle.local_addr();

    let start = Instant::now();
    let mut migrated = false;
    let mut verified_at_migration = 0;
    loop {
        let now = start.elapsed().as_millis() as u64;
        server.update(now);
        for c in clients.iter_mut() {
            let slot = c.slot().unwrap_or(0) as u32;
            c.update(now, &mut |tick| bot_input(4, slot, tick));
        }
        if now > 3000 && !migrated {
            // The client's local address changes (like switching from Wi-Fi to cellular).
            handle.rebind();
            migrated = true;
            verified_at_migration = clients[1].session().map_or(0, |s| s.verified_tick());
        }
        if now > 7000 {
            break;
        }
        std::thread::sleep(Duration::from_millis(4));
    }

    assert!(verified_at_migration > 60, "match had not started before migration");
    let after = handle.local_addr();
    assert_ne!(before.port(), after.port(), "local address did not change");

    for (i, c) in clients.iter().enumerate() {
        let n = c.stats();
        assert_eq!(c.state(), ClientState::Playing, "client {i}: {n:?}");
        assert_eq!(n.desyncs, 0, "client {i} diverged");
        assert!(n.checksums_ok >= 5, "client {i}: {n:?}");
        // The address change must not be visible to the game protocol: no reconnect, no state download.
        assert_eq!(n.reconnects, 0, "client {i} reconnected");
        assert_eq!(n.syncs, 0, "client {i} downloaded state");
    }
    let progressed = clients[1].session().unwrap().verified_tick() - verified_at_migration;
    assert!(progressed > 150, "only {progressed} ticks verified after migration");
    assert_eq!(server.stats().timeouts, 0);
    assert_eq!(server.stats().reconnects, 0);
    assert_eq!(server.connected_players(), 2);
}

#[test]
fn client_with_wrong_certificate_cannot_connect() {
    let server = QuicServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    // Another server's certificate.
    let other = QuicServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut client = QuicClient::connect(server.local_addr(), other.certificate()).unwrap();
    let mut good = QuicClient::connect(server.local_addr(), server.certificate()).unwrap();

    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1500) {
        client.send(Server, b"hello");
        good.send(Server, b"hello");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(good.is_connected(), "client with the correct certificate could not connect");
    assert!(!client.is_connected(), "client with the wrong certificate connected");
    assert_eq!(server.connection_count(), 1);
}

/// Thin sharing wrapper so the same `QuicClient` can be handed to the driver as its
/// transport while the test can still call `rebind`.
struct MigrateHandle(std::sync::Arc<std::sync::Mutex<QuicClient>>);

struct Shared(std::sync::Arc<std::sync::Mutex<QuicClient>>);

impl MigrateHandle {
    fn new(c: QuicClient) -> Self {
        MigrateHandle(std::sync::Arc::new(std::sync::Mutex::new(c)))
    }
    fn transport(&self) -> Shared {
        Shared(self.0.clone())
    }
    fn rebind(&self) {
        self.0.lock().unwrap().rebind().unwrap();
    }
    fn local_addr(&self) -> SocketAddr {
        self.0.lock().unwrap().local_addr().unwrap()
    }
}

impl Transport for Shared {
    type Addr = Server;
    fn send(&mut self, to: Server, data: &[u8]) {
        self.0.lock().unwrap().send(to, data)
    }
    fn recv(&mut self) -> Option<(Server, Vec<u8>)> {
        self.0.lock().unwrap().recv()
    }
}
