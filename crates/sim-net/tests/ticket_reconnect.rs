//! A ticketed match: a player whose ticket has expired by the time their connection drops can
//! still come back to their own slot (with the session token), but nobody can join with it.

use sim_core::SessionConfig;
use sim_net::proto::REJECT_AUTH;
use sim_net::{
    Auth, ClientConfig, ClientState, JoinTicket, LinkConditions, MemEndpoint, MemoryNet, NetClient, NetServer,
    ServerConfig,
};
use sim_testkit::{bot_input, Arena};

type Server = NetServer<Arena, MemEndpoint>;
type Client = NetClient<Arena, MemEndpoint>;

const KEY: [u8; 32] = [5; 32];
const MATCH: u64 = 77;
/// The tickets expire at this Unix time.
const EXPIRES: u64 = 1_000;

fn ticket(slot: u8, player_id: u64) -> sim_net::TicketBytes {
    JoinTicket { match_id: MATCH, slot, player_id, expires_unix: EXPIRES }.sign(&KEY)
}

struct Sim {
    net: MemoryNet,
    server: Server,
    server_addr: u32,
    clients: Vec<Client>,
    ids: Vec<u32>,
    now: u64,
}

impl Sim {
    fn new() -> Self {
        let net = MemoryNet::new(9);
        let server_ep = net.endpoint(LinkConditions::PERFECT);
        let server_addr = server_ep.id();
        let config = ServerConfig {
            session: SessionConfig { seed: 1, players: 2 },
            checksum_interval: 30,
            timeout_ms: 2000,
            token_seed: 0xBEEF,
            auth: Some(Auth { key: KEY, match_id: MATCH }),
        };
        let mut server = Server::new(server_ep, config);
        server.set_wall_clock(EXPIRES - 60);
        let mut sim = Sim { net, server, server_addr, clients: Vec::new(), ids: Vec::new(), now: 0 };
        for (slot, player) in [(0u8, 11u64), (1, 22)] {
            sim.add_client(ClientConfig { ticket: Some(ticket(slot, player)), ..ClientConfig::default() });
        }
        sim
    }

    fn add_client(&mut self, config: ClientConfig) -> usize {
        let ep = self.net.endpoint(LinkConditions::new(20, 5, 0));
        self.ids.push(ep.id());
        self.clients.push(Client::new(ep, self.server_addr, config));
        self.clients.len() - 1
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.net.set_time(self.now);
            if self.now % 2 == 0 {
                self.server.update(self.now);
            }
            for (i, c) in self.clients.iter_mut().enumerate() {
                if self.now % 16 == (i as u64 * 5) % 16 {
                    let slot = c.slot().unwrap_or(0) as u32;
                    c.update(self.now, &mut |tick| bot_input(3, slot, tick));
                }
            }
            self.now += 1;
        }
    }
}

#[test]
fn returning_player_is_let_back_in_after_the_ticket_expires() {
    let mut sim = Sim::new();
    sim.run(3_000);
    assert_eq!(sim.clients[0].state(), ClientState::Playing);
    assert_eq!(sim.clients[1].state(), ClientState::Playing);

    // Long into the match the tickets have expired; then player 0's connection drops
    // (a backgrounded browser tab) and the server times them out.
    sim.server.set_wall_clock(EXPIRES + 600);
    sim.net.set_cut(sim.ids[0], true);
    sim.run(5_000);
    assert!(!sim.server.session().is_connected(0));

    // The connection returns: the client reconnects with its old ticket and token.
    sim.net.set_cut(sim.ids[0], false);
    sim.run(4_000);
    let n = sim.clients[0].stats();
    assert_eq!(sim.clients[0].state(), ClientState::Playing, "{n:?}");
    assert_eq!(sim.clients[0].slot(), Some(0));
    assert!(n.reconnects >= 1);
    assert_eq!(n.desyncs, 0);
    assert!(sim.server.session().is_connected(0));
}

#[test]
fn expired_ticket_without_the_slot_token_is_rejected() {
    let mut sim = Sim::new();
    sim.run(3_000);
    sim.server.set_wall_clock(EXPIRES + 600);
    // Someone else holding player 0's (expired) ticket but not the session token.
    let thief = sim.add_client(ClientConfig { ticket: Some(ticket(0, 11)), ..ClientConfig::default() });
    // A wrong token is not enough either.
    let guesser = sim.add_client(ClientConfig { ticket: Some(ticket(1, 22)), token: 12345, ..ClientConfig::default() });
    sim.run(2_000);
    assert_eq!(sim.clients[thief].state(), ClientState::Rejected(REJECT_AUTH));
    assert_eq!(sim.clients[guesser].state(), ClientState::Rejected(REJECT_AUTH));
    assert_eq!(sim.clients[0].state(), ClientState::Playing);
    assert_eq!(sim.clients[1].state(), ClientState::Playing);
}
