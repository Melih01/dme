//! Hidden information through a referee: a sealed-bid game where each player's bid must stay
//! secret until both have bid. Raw inputs reach only the server; confirmed (public) inputs and
//! the shared state carry a bid only once it is revealed.

use bytemuck::{Pod, Zeroable};
use sim_core::frame::LayoutBuilder;
use sim_core::{Game, Referee, SessionConfig, Sim, World};
use sim_rollback::{ClientSession, ServerSession};

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
#[repr(C)]
struct Input {
    /// Raw: the player's secret bid (0 = none yet). Public: always 0.
    bid: u8,
    /// Public only: 1 = "this player has bid", 2 = "revealed", with `value` set.
    flag: u8,
    value: u8,
    _pad: u8,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Pod, Zeroable)]
#[repr(C)]
struct Table {
    has_bid: [u8; 2],
    revealed: [u8; 2],
}

struct SealedBid;

impl Game for SealedBid {
    type Input = Input;
    const NAME: &'static str = "sealed-bid";

    fn register(layout: &mut LayoutBuilder) {
        layout.resource::<Table>("Table");
    }

    fn init(_world: &mut World, _config: &SessionConfig) {}

    fn pre_physics(world: &mut World, inputs: &[Input]) {
        let t = world.frame.res_mut::<Table>();
        for (p, i) in inputs.iter().enumerate() {
            match i.flag {
                1 => t.has_bid[p] = 1,
                2 => t.revealed[p] = i.value,
                _ => {}
            }
        }
    }

    fn referee(_config: &SessionConfig, entropy: u64) -> Option<Box<dyn Referee<Self>>> {
        Some(Box::new(Auctioneer { bids: [0; 2], revealed: false, entropy }))
    }

    fn predict_local(_input: &Input) -> Option<Input> {
        None
    }
}

struct Auctioneer {
    bids: [u8; 2],
    revealed: bool,
    entropy: u64,
}

impl Referee<SealedBid> for Auctioneer {
    fn referee(&mut self, world: &World, inputs: &mut [Input]) {
        let t = world.frame.res::<Table>();
        for (p, input) in inputs.iter_mut().enumerate() {
            if self.bids[p] == 0 && input.bid != 0 {
                self.bids[p] = input.bid;
            }
            *input = Input::default();
            if self.revealed {
                continue;
            }
            if self.bids.iter().all(|b| *b != 0) && t.has_bid == [1, 1] {
                *input = Input { bid: 0, flag: 2, value: self.bids[p], _pad: 0 };
            } else if self.bids[p] != 0 && t.has_bid[p] == 0 {
                *input = Input { bid: 0, flag: 1, value: 0, _pad: 0 };
            }
        }
        if inputs.iter().all(|i| i.flag == 2) {
            self.revealed = true;
        }
    }

    fn private_view(&self, _world: &World, player: usize) -> Vec<u8> {
        let _ = self.entropy;
        vec![self.bids[player]]
    }
}

const CFG: SessionConfig = SessionConfig { seed: 5, players: 2 };

#[test]
fn bids_stay_secret_until_both_are_in() {
    let mut server = ServerSession::<SealedBid>::with_entropy(CFG, 10, 1);
    let mut client = ClientSession::<SealedBid>::new(CFG, 0, 10, 8);
    assert!(server.has_referee());
    // Player 0 bids 7 at once; player 1 bids 3 from tick 20.
    for tick in 0..40u32 {
        let raw0 = Input { bid: 7, ..Input::default() };
        let raw1 = Input { bid: if tick >= 20 { 3 } else { 0 }, ..Input::default() };
        server.submit(0, tick, raw0);
        server.submit(1, tick, raw1);
        client.predict(raw0).unwrap();
        server.advance();
        let frame = server.frame(tick).unwrap().to_vec();
        assert!(frame.iter().all(|i| i.bid == 0), "raw bids never become public");
        if tick < 20 {
            assert!(frame.iter().all(|i| i.value == 0), "tick {tick}: nothing revealed before both bid");
            assert_eq!(server.private_view(0), vec![7]);
            assert_eq!(server.private_view(1), vec![0]);
        }
        client.add_confirmed(tick, &frame);
        client.reconcile(8);
    }
    let table = *server.sim().world.frame.res::<Table>();
    assert_eq!(table.revealed, [7, 3]);
    assert_eq!(client.sim().hash(), server.sim().hash(), "client simulated only public inputs");
    // The replay holds public inputs only and reproduces the match without the referee's secrets.
    let replay = server.replay();
    let mut sim = Sim::<SealedBid>::new(CFG);
    for f in &replay.frames {
        sim.step(f);
    }
    assert_eq!(sim.hash(), server.sim().hash());
}

#[test]
fn games_without_referee_are_unchanged() {
    let server = ServerSession::<sim_testkit::Arena>::new(SessionConfig { seed: 1, players: 2 }, 10);
    assert!(!server.has_referee());
    assert!(server.private_view(0).is_empty());
}
