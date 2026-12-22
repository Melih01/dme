//! Encrypted transport: unreliable datagrams over QUIC (quinn).
//!
//! Implements the `sim_net::Transport` interface; drivers use it the same way as plain UDP.
//! What QUIC provides:
//!
//! - **Encryption and integrity** (TLS 1.3): packets cannot be read or modified in transit.
//! - **Server identity:** the client talks only to a server holding the certificate it was given in advance.
//! - **Connection migration:** the connection survives a change of client address (Wi-Fi → cellular).
//!   Since the server side uses a connection ID instead of an address, the game protocol
//!   never sees the address change.
//!
//! Development setup: the server generates a self-signed certificate at startup and the
//! client pins it. In production the certificate (or its fingerprint) is distributed over
//! a secure channel via the matchmaking service.

use bytes::Bytes;
use quinn::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use sim_net::Transport;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Server name in the certificate and the TLS handshake.
const SERVER_NAME: &str = "sim-server";

fn transport_config() -> Result<quinn::TransportConfig, Error> {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(Duration::from_secs(10).try_into()?));
    t.keep_alive_interval(Some(Duration::from_secs(2)));
    t.datagram_receive_buffer_size(Some(1 << 20));
    t.datagram_send_buffer_size(1 << 20);
    Ok(t)
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build()
}

/// ID of a connection on the server side. Stays the same even if the address changes.
pub type ConnId = u64;

pub struct QuicServer {
    conns: Arc<Mutex<HashMap<ConnId, quinn::Connection>>>,
    rx: Receiver<(ConnId, Vec<u8>)>,
    addr: SocketAddr,
    certificate: Vec<u8>,
    // Last field: dropped after the connections and the channel are closed.
    _runtime: tokio::runtime::Runtime,
}

/// The server's TLS identity: self-signed certificate and private key (both DER).
/// The certificate is distributed to clients; the key is kept secret.
#[derive(Clone)]
pub struct Identity {
    pub certificate: Vec<u8>,
    pub key: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Result<Self, Error> {
        let generated = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])?;
        Ok(Identity { certificate: generated.cert.der().to_vec(), key: generated.key_pair.serialize_der() })
    }
}

impl QuicServer {
    /// Generates a new identity on every call (for tests and temporary servers).
    pub fn bind(addr: SocketAddr) -> Result<Self, Error> {
        Self::bind_with(addr, &Identity::generate()?)
    }

    /// Listens with the given identity; if the identity is persisted, the certificate stays the same across restarts.
    pub fn bind_with(addr: SocketAddr, identity: &Identity) -> Result<Self, Error> {
        let rt = runtime()?;
        let certificate = identity.certificate.clone();
        let key = PrivatePkcs8KeyDer::from(identity.key.clone());
        let mut config =
            quinn::ServerConfig::with_single_cert(vec![CertificateDer::from(certificate.clone())], key.into())?;
        config.transport_config(Arc::new(transport_config()?));

        let endpoint = {
            let _guard = rt.enter();
            quinn::Endpoint::server(config, addr)?
        };
        let addr = endpoint.local_addr()?;
        let (tx, rx) = channel();
        let conns: Arc<Mutex<HashMap<ConnId, quinn::Connection>>> = Arc::new(Mutex::new(HashMap::new()));
        let table = conns.clone();
        rt.spawn(async move {
            let mut next: ConnId = 1;
            while let Some(incoming) = endpoint.accept().await {
                let id = next;
                next += 1;
                let tx = tx.clone();
                let table = table.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    table.lock().unwrap().insert(id, conn.clone());
                    while let Ok(datagram) = conn.read_datagram().await {
                        if tx.send((id, datagram.to_vec())).is_err() {
                            break;
                        }
                    }
                    table.lock().unwrap().remove(&id);
                });
            }
        });
        Ok(QuicServer { conns, rx, addr, certificate, _runtime: rt })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The server certificate (DER) to distribute to clients.
    pub fn certificate(&self) -> &[u8] {
        &self.certificate
    }

    pub fn connection_count(&self) -> usize {
        self.conns.lock().unwrap().len()
    }

    /// Current remote address of a connection (changes after migration).
    pub fn remote_addr(&self, id: ConnId) -> Option<SocketAddr> {
        self.conns.lock().unwrap().get(&id).map(|c| c.remote_address())
    }
}

impl Transport for QuicServer {
    type Addr = ConnId;

    fn send(&mut self, to: ConnId, data: &[u8]) {
        if let Some(conn) = self.conns.lock().unwrap().get(&to) {
            // A datagram that cannot be sent is equivalent to a lost packet; the protocol tolerates it.
            let _ = conn.send_datagram(Bytes::copy_from_slice(data));
        }
    }

    fn recv(&mut self) -> Option<(ConnId, Vec<u8>)> {
        self.rx.try_recv().ok()
    }
}

/// On the client side there is a single peer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Server;

pub struct QuicClient {
    conn: Arc<Mutex<Option<quinn::Connection>>>,
    endpoint: quinn::Endpoint,
    rx: Receiver<Vec<u8>>,
    /// Present until `drop`, which shuts it down on a background thread.
    runtime: Option<tokio::runtime::Runtime>,
}

/// How long a dropped client keeps its connection alive in the background: long enough for the
/// last datagrams (e.g. "leave the queue", "bye") to reach the socket.
const FAREWELL: Duration = Duration::from_millis(250);

impl Drop for QuicClient {
    /// Datagrams are sent by the runtime, not by `send` itself: shutting it down right away would
    /// lose a message sent just before the drop. The caller (a game's main thread) never waits.
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else { return };
        let endpoint = self.endpoint.clone();
        let farewell = move || {
            std::thread::sleep(FAREWELL);
            endpoint.close(0u32.into(), b"");
            std::thread::sleep(Duration::from_millis(50));
            runtime.shutdown_timeout(Duration::from_millis(100));
        };
        // If no thread can be started the runtime is simply dropped with the closure.
        let _ = std::thread::Builder::new().name("quic-farewell".into()).spawn(farewell);
    }
}

impl QuicClient {
    /// Connects in the background and retries automatically when the connection drops.
    /// Packets sent before the connection is established are dropped (the protocol resends anyway).
    pub fn connect(server: SocketAddr, certificate: &[u8]) -> Result<Self, Error> {
        let rt = runtime()?;
        let mut roots = quinn::rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(certificate.to_vec()))?;
        let mut config = quinn::ClientConfig::with_root_certificates(Arc::new(roots))?;
        config.transport_config(Arc::new(transport_config()?));

        let endpoint = {
            let _guard = rt.enter();
            let bind: SocketAddr = if server.is_ipv4() { "0.0.0.0:0".parse()? } else { "[::]:0".parse()? };
            let mut e = quinn::Endpoint::client(bind)?;
            e.set_default_client_config(config);
            e
        };
        let (tx, rx) = channel();
        let conn: Arc<Mutex<Option<quinn::Connection>>> = Arc::new(Mutex::new(None));
        let slot = conn.clone();
        let ep = endpoint.clone();
        rt.spawn(async move {
            loop {
                let attempt = match ep.connect(server, SERVER_NAME) {
                    Ok(connecting) => connecting.await.ok(),
                    Err(_) => None,
                };
                if let Some(c) = attempt {
                    *slot.lock().unwrap() = Some(c.clone());
                    while let Ok(datagram) = c.read_datagram().await {
                        if tx.send(datagram.to_vec()).is_err() {
                            return;
                        }
                    }
                    *slot.lock().unwrap() = None;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        });
        Ok(QuicClient { conn, endpoint, rx, runtime: Some(rt) })
    }

    pub fn is_connected(&self) -> bool {
        self.conn.lock().unwrap().is_some()
    }

    /// QUIC path statistics of the connection: `(packets sent, packets counted as lost)`. Since
    /// QUIC acknowledges every packet, loss is measured exactly on the sender side (useful for load testing).
    pub fn path_stats(&self) -> Option<(u64, u64)> {
        self.conn.lock().unwrap().as_ref().map(|c| {
            let s = c.stats();
            (s.path.sent_packets, s.path.lost_packets)
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Replaces the local socket with a new one (emulates or reacts to a network interface
    /// change). The QUIC connection migrates to the new address without dropping.
    pub fn rebind(&self) -> std::io::Result<()> {
        let bind = if self.endpoint.local_addr()?.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        // Registering the new socket requires the runtime context.
        let _guard = self.runtime.as_ref().map(|rt| rt.enter());
        self.endpoint.rebind(std::net::UdpSocket::bind(bind)?)
    }
}

impl Transport for QuicClient {
    type Addr = Server;

    fn send(&mut self, _to: Server, data: &[u8]) {
        if let Some(conn) = self.conn.lock().unwrap().as_ref() {
            let _ = conn.send_datagram(Bytes::copy_from_slice(data));
        }
    }

    fn recv(&mut self) -> Option<(Server, Vec<u8>)> {
        self.rx.try_recv().ok().map(|d| (Server, d))
    }
}
