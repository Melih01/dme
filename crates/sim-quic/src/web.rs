//! Stand-in for the QUIC transport on Emscripten: the same public types as `native.rs`, but
//! every attempt to bind or connect fails, because a browser cannot open UDP sockets.

use sim_net::Transport;
use std::net::SocketAddr;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const UNAVAILABLE: &str = "QUIC is not available in the browser";

fn unavailable() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Unsupported, UNAVAILABLE)
}

/// ID of a connection on the server side.
pub type ConnId = u64;

/// The server's TLS identity; cannot be generated in the browser.
#[derive(Clone)]
pub struct Identity {
    pub certificate: Vec<u8>,
    pub key: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Result<Self, Error> {
        Err(UNAVAILABLE.into())
    }
}

/// Never constructed: `bind` and `bind_with` always fail.
pub struct QuicServer {
    addr: SocketAddr,
}

impl QuicServer {
    pub fn bind(_addr: SocketAddr) -> Result<Self, Error> {
        Err(UNAVAILABLE.into())
    }

    pub fn bind_with(_addr: SocketAddr, _identity: &Identity) -> Result<Self, Error> {
        Err(UNAVAILABLE.into())
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn certificate(&self) -> &[u8] {
        &[]
    }

    pub fn connection_count(&self) -> usize {
        0
    }

    pub fn remote_addr(&self, _id: ConnId) -> Option<SocketAddr> {
        None
    }
}

impl Transport for QuicServer {
    type Addr = ConnId;

    fn send(&mut self, _to: ConnId, _data: &[u8]) {}

    fn recv(&mut self) -> Option<(ConnId, Vec<u8>)> {
        None
    }
}

/// On the client side there is a single peer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Server;

/// Never constructed: `connect` always fails.
pub struct QuicClient {
    _private: (),
}

impl QuicClient {
    pub fn connect(_server: SocketAddr, _certificate: &[u8]) -> Result<Self, Error> {
        Err(UNAVAILABLE.into())
    }

    pub fn is_connected(&self) -> bool {
        false
    }

    pub fn path_stats(&self) -> Option<(u64, u64)> {
        None
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Err(unavailable())
    }

    pub fn rebind(&self) -> std::io::Result<()> {
        Err(unavailable())
    }
}

impl Transport for QuicClient {
    type Addr = Server;

    fn send(&mut self, _to: Server, _data: &[u8]) {}

    fn recv(&mut self) -> Option<(Server, Vec<u8>)> {
        None
    }
}
