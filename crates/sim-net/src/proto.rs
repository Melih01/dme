//! Wire protocol.
//!
//! Every packet starts with a two-byte protocol id and a one-byte message type; the body is
//! bit-packed. Inputs are compressed with a "same as previous" bit: since players hold the
//! same keys on most ticks, a repeated input takes a single bit.
//!
//! Decoders operate on untrusted data: every length field is bounded, and no input can cause
//! a panic or an unbounded allocation.

use crate::bits::{BitReader, BitWriter, DecodeError};
use bytemuck::Pod;

/// Protocol id; bumped whenever the message format changes (packets from old clients are treated as malformed).
/// 0x5133: client-to-server desync report (`ClientMsg::Desync`).
pub const PROTOCOL_ID: u16 = 0x5133;
/// Upper bound for a single packet. Kept below the payload a QUIC datagram can carry after
/// its own headers at the initial path MTU (1200 bytes).
pub const MAX_PACKET: usize = 1100;
pub const CHUNK_SIZE: usize = 1000;
pub const MAX_FRAMES_PER_PACKET: usize = 64;
pub const MAX_INPUTS_PER_PACKET: usize = 32;
pub const MAX_MISSING_PER_ACK: usize = 128;
/// Largest private view (`ServerMsg::Private`), so it always fits in one packet.
pub const MAX_PRIVATE_BYTES: usize = 1024;
/// Largest accepted state transfer (guards against corrupt length fields).
pub const MAX_SNAPSHOT_BYTES: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum ClientMsg<I> {
    /// Connection request. A `token` of 0 means a new player; otherwise, a return to a previous slot.
    Hello { content_id: u64, token: u64, ticket: Option<crate::auth::TicketBytes> },
    Input {
        /// The next confirmed tick the client needs (all earlier ones have been received).
        ack: u32,
        /// The client's clock at send time; the server echoes it back unchanged (RTT measurement).
        client_ms: u32,
        first_tick: u32,
        inputs: Vec<I>,
    },
    SnapshotRequest,
    SnapshotAck { id: u32, done: bool, missing: Vec<u16> },
    Bye,
    /// The client reports that its state hash at `tick` differs from the server's (and then
    /// requests the state). The server counts and logs it: a desync points to an engine bug
    /// or a tampered client.
    Desync { tick: u32, local: u64, server: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Welcome {
    pub slot: u8,
    pub players: u8,
    pub seed: u64,
    pub token: u64,
    pub tick_hz: u8,
    pub checksum_interval: u16,
    pub server_tick: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ServerMsg<I> {
    Welcome(Welcome),
    Reject { reason: u8 },
    Frames {
        /// The next tick the server will simulate.
        server_tick: u32,
        echo_ms: u32,
        first_tick: u32,
        /// `frames[k]` holds every player's input for tick `first_tick + k`.
        frames: Vec<Vec<I>>,
        /// `(tick, low 64 bits of the state hash at that tick)`.
        checksums: Vec<(u32, u64)>,
    },
    SnapshotChunk { id: u32, tick: u32, total_len: u32, index: u16, payload: Vec<u8> },
    /// Data only this client may see (`Referee::private_view`), as of the state at `tick`.
    Private { tick: u32, data: Vec<u8> },
}

/// Block size used when searching for matches in delta encoding.
const DELTA_BLOCK: usize = 32;

fn block_hash(block: &[u8]) -> u64 {
    // FNV-1a; only used to find candidates, a match is then verified byte by byte.
    block.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

fn put_var(out: &mut Vec<u8>, mut v: usize) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_var(bytes: &[u8], at: &mut usize) -> Result<usize, DecodeError> {
    let mut v = 0usize;
    for shift in (0..35).step_by(7) {
        let b = *bytes.get(*at).ok_or(DecodeError)?;
        *at += 1;
        v |= ((b & 0x7f) as usize) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
    }
    Err(DecodeError)
}

/// Delta-encodes `bytes` against `base`: regions also present in `base` (e.g. static level
/// geometry) become copy commands. Stream layout: output length, followed by repeated
/// (literal byte count, literal bytes, copy length, offset in `base`) records.
fn delta_encode(base: &[u8], bytes: &[u8]) -> Vec<u8> {
    let mut index = std::collections::HashMap::new();
    for (i, block) in base.chunks_exact(DELTA_BLOCK).enumerate() {
        index.entry(block_hash(block)).or_insert(i * DELTA_BLOCK);
    }
    let mut out = Vec::new();
    put_var(&mut out, bytes.len());
    let (mut at, mut literal) = (0, 0);
    while at < bytes.len() {
        let found = bytes.get(at..at + DELTA_BLOCK).and_then(|block| {
            let from = *index.get(&block_hash(block))?;
            (base[from..from + DELTA_BLOCK] == *block).then_some(from)
        });
        let Some(from) = found else {
            at += 1;
            continue;
        };
        let len = base[from..].iter().zip(&bytes[at..]).take_while(|(a, b)| a == b).count();
        put_var(&mut out, at - literal);
        out.extend_from_slice(&bytes[literal..at]);
        put_var(&mut out, len);
        put_var(&mut out, from);
        at += len;
        literal = at;
    }
    if literal < bytes.len() {
        put_var(&mut out, bytes.len() - literal);
        out.extend_from_slice(&bytes[literal..]);
        put_var(&mut out, 0);
        put_var(&mut out, 0);
    }
    out
}

fn delta_decode(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut at = 0;
    let total = get_var(delta, &mut at)?;
    if total > MAX_SNAPSHOT_BYTES {
        return Err(DecodeError);
    }
    let mut out = Vec::new();
    while out.len() < total {
        let literal = get_var(delta, &mut at)?;
        let end = at.checked_add(literal).ok_or(DecodeError)?;
        out.extend_from_slice(delta.get(at..end).ok_or(DecodeError)?);
        at = end;
        let len = get_var(delta, &mut at)?;
        let from = get_var(delta, &mut at)?;
        let end = from.checked_add(len).ok_or(DecodeError)?;
        // A record that makes no progress, or output that overflows, means a corrupt stream.
        if literal + len == 0 || out.len() + len > total {
            return Err(DecodeError);
        }
        out.extend_from_slice(base.get(from..end).ok_or(DecodeError)?);
    }
    if at == delta.len() && out.len() == total {
        Ok(out)
    } else {
        Err(DecodeError)
    }
}

/// Compression for state transfer. `base` is the initial state both ends can produce on their
/// own (`Sim::new(config).encode()`): the state is delta-encoded against it so static level
/// geometry is not transferred, and the remainder is compressed with LZ4.
pub fn compress_state(base: &[u8], bytes: &[u8]) -> Vec<u8> {
    lz4_flex::compress_prepend_size(&delta_encode(base, bytes))
}

/// Decompresses `compress_state` output with the same `base`. The input is untrusted: if the
/// declared lengths exceed the limit, it is rejected before allocating.
pub fn decompress_state(base: &[u8], bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let declared = bytes.get(..4).ok_or(DecodeError)?;
    let declared = u32::from_le_bytes(declared.try_into().unwrap()) as usize;
    if declared > MAX_SNAPSHOT_BYTES {
        return Err(DecodeError);
    }
    let delta = lz4_flex::decompress_size_prepended(bytes).map_err(|_| DecodeError)?;
    delta_decode(base, &delta)
}

pub const REJECT_CONTENT: u8 = 1;
pub const REJECT_FULL: u8 = 2;
/// The join ticket is missing, forged, for another match, or expired.
pub const REJECT_AUTH: u8 = 3;

fn header(kind: u8) -> BitWriter {
    let mut w = BitWriter::new();
    w.u16(PROTOCOL_ID);
    w.u8(kind);
    w
}

fn open(bytes: &[u8]) -> Result<(u8, BitReader<'_>), DecodeError> {
    let mut r = BitReader::new(bytes);
    if r.u16()? != PROTOCOL_ID {
        return Err(DecodeError);
    }
    Ok((r.u8()?, r))
}

fn write_input<I: Pod>(w: &mut BitWriter, input: &I, prev: Option<&I>) {
    let same = prev.is_some_and(|p| bytemuck::bytes_of(p) == bytemuck::bytes_of(input));
    w.bool(same);
    if !same {
        w.bytes(bytemuck::bytes_of(input));
    }
}

fn read_input<I: Pod>(r: &mut BitReader<'_>, prev: Option<&I>) -> Result<I, DecodeError> {
    if r.bool()? {
        return prev.copied().ok_or(DecodeError);
    }
    let mut v = I::zeroed();
    r.bytes(bytemuck::bytes_of_mut(&mut v))?;
    Ok(v)
}

impl<I: Pod> ClientMsg<I> {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ClientMsg::Hello { content_id, token, ticket } => {
                let mut w = header(1);
                w.u64(*content_id);
                w.u64(*token);
                w.bool(ticket.is_some());
                if let Some(t) = ticket {
                    w.bytes(t);
                }
                w.finish()
            }
            ClientMsg::Input { ack, client_ms, first_tick, inputs } => {
                let mut w = header(2);
                w.varint(*ack as u64);
                w.u32(*client_ms);
                w.varint(*first_tick as u64);
                let n = inputs.len().min(MAX_INPUTS_PER_PACKET);
                w.u8(n as u8);
                for k in 0..n {
                    write_input(&mut w, &inputs[k], k.checked_sub(1).map(|p| &inputs[p]));
                }
                w.finish()
            }
            ClientMsg::SnapshotRequest => header(3).finish(),
            ClientMsg::SnapshotAck { id, done, missing } => {
                let mut w = header(4);
                w.u32(*id);
                w.bool(*done);
                let n = missing.len().min(MAX_MISSING_PER_ACK);
                w.u8(n as u8);
                for m in &missing[..n] {
                    w.u16(*m);
                }
                w.finish()
            }
            ClientMsg::Bye => header(5).finish(),
            ClientMsg::Desync { tick, local, server } => {
                let mut w = header(6);
                w.u32(*tick);
                w.u64(*local);
                w.u64(*server);
                w.finish()
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let (kind, mut r) = open(bytes)?;
        Ok(match kind {
            1 => {
                let content_id = r.u64()?;
                let token = r.u64()?;
                let ticket = if r.bool()? {
                    let mut t = [0u8; crate::auth::TICKET_LEN];
                    r.bytes(&mut t)?;
                    Some(t)
                } else {
                    None
                };
                ClientMsg::Hello { content_id, token, ticket }
            }
            2 => {
                let ack = r.varint32()?;
                let client_ms = r.u32()?;
                let first_tick = r.varint32()?;
                let n = r.u8()? as usize;
                if n > MAX_INPUTS_PER_PACKET {
                    return Err(DecodeError);
                }
                let mut inputs: Vec<I> = Vec::with_capacity(n);
                for _ in 0..n {
                    let v = read_input(&mut r, inputs.last())?;
                    inputs.push(v);
                }
                ClientMsg::Input { ack, client_ms, first_tick, inputs }
            }
            3 => ClientMsg::SnapshotRequest,
            4 => {
                let id = r.u32()?;
                let done = r.bool()?;
                let n = r.u8()? as usize;
                if n > MAX_MISSING_PER_ACK {
                    return Err(DecodeError);
                }
                let mut missing = Vec::with_capacity(n);
                for _ in 0..n {
                    missing.push(r.u16()?);
                }
                ClientMsg::SnapshotAck { id, done, missing }
            }
            5 => ClientMsg::Bye,
            6 => ClientMsg::Desync { tick: r.u32()?, local: r.u64()?, server: r.u64()? },
            _ => return Err(DecodeError),
        })
    }
}

/// Maximum number of frames that fit in one packet in a match with `players` players.
pub fn frames_per_packet<I: Pod>(players: usize) -> usize {
    let worst_bits = players * (core::mem::size_of::<I>() * 8 + 1);
    ((MAX_PACKET - 240) * 8 / worst_bits.max(1)).clamp(1, MAX_FRAMES_PER_PACKET)
}

impl<I: Pod> ServerMsg<I> {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ServerMsg::Welcome(m) => {
                let mut w = header(1);
                w.u8(m.slot);
                w.u8(m.players);
                w.u64(m.seed);
                w.u64(m.token);
                w.u8(m.tick_hz);
                w.u16(m.checksum_interval);
                w.varint(m.server_tick as u64);
                w.finish()
            }
            ServerMsg::Reject { reason } => {
                let mut w = header(2);
                w.u8(*reason);
                w.finish()
            }
            ServerMsg::Frames { server_tick, echo_ms, first_tick, frames, checksums } => {
                let mut w = header(3);
                w.varint(*server_tick as u64);
                w.u32(*echo_ms);
                w.varint(*first_tick as u64);
                let n = frames.len().min(MAX_FRAMES_PER_PACKET);
                w.u8(n as u8);
                for k in 0..n {
                    for (p, input) in frames[k].iter().enumerate() {
                        write_input(&mut w, input, k.checked_sub(1).map(|j| &frames[j][p]));
                    }
                }
                let c = checksums.len().min(15);
                w.bits(c as u64, 4);
                for (tick, hash) in &checksums[..c] {
                    w.varint(*tick as u64);
                    w.u64(*hash);
                }
                w.finish()
            }
            ServerMsg::SnapshotChunk { id, tick, total_len, index, payload } => {
                let mut w = header(4);
                w.u32(*id);
                w.varint(*tick as u64);
                w.varint(*total_len as u64);
                w.u16(*index);
                w.u16(payload.len() as u16);
                w.bytes(payload);
                w.finish()
            }
            ServerMsg::Private { tick, data } => {
                let mut w = header(5);
                w.varint(*tick as u64);
                let n = data.len().min(MAX_PRIVATE_BYTES);
                w.u16(n as u16);
                w.bytes(&data[..n]);
                w.finish()
            }
        }
    }

    /// `players`: number of players in the match (needed to decode frames; may be 0 before `Welcome`).
    pub fn decode(bytes: &[u8], players: usize) -> Result<Self, DecodeError> {
        let (kind, mut r) = open(bytes)?;
        Ok(match kind {
            1 => ServerMsg::Welcome(Welcome {
                slot: r.u8()?,
                players: r.u8()?,
                seed: r.u64()?,
                token: r.u64()?,
                tick_hz: r.u8()?,
                checksum_interval: r.u16()?,
                server_tick: r.varint32()?,
            }),
            2 => ServerMsg::Reject { reason: r.u8()? },
            3 => {
                let server_tick = r.varint32()?;
                let echo_ms = r.u32()?;
                let first_tick = r.varint32()?;
                let n = r.u8()? as usize;
                if n > MAX_FRAMES_PER_PACKET || (n > 0 && players == 0) {
                    return Err(DecodeError);
                }
                let mut frames: Vec<Vec<I>> = Vec::with_capacity(n);
                for k in 0..n {
                    let mut frame = Vec::with_capacity(players);
                    for p in 0..players {
                        let prev = k.checked_sub(1).map(|j| &frames[j][p]);
                        frame.push(read_input(&mut r, prev)?);
                    }
                    frames.push(frame);
                }
                let c = r.bits(4)? as usize;
                let mut checksums = Vec::with_capacity(c);
                for _ in 0..c {
                    checksums.push((r.varint32()?, r.u64()?));
                }
                ServerMsg::Frames { server_tick, echo_ms, first_tick, frames, checksums }
            }
            4 => {
                let id = r.u32()?;
                let tick = r.varint32()?;
                let total_len = r.varint32()?;
                let index = r.u16()?;
                let len = r.u16()? as usize;
                if len > CHUNK_SIZE || total_len as usize > MAX_SNAPSHOT_BYTES {
                    return Err(DecodeError);
                }
                let mut payload = vec![0u8; len];
                r.bytes(&mut payload)?;
                ServerMsg::SnapshotChunk { id, tick, total_len, index, payload }
            }
            5 => {
                let tick = r.varint32()?;
                let len = r.u16()? as usize;
                if len > MAX_PRIVATE_BYTES {
                    return Err(DecodeError);
                }
                let mut data = vec![0u8; len];
                r.bytes(&mut data)?;
                ServerMsg::Private { tick, data }
            }
            _ => return Err(DecodeError),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sim_math::Rng;

    type I = [u8; 4];

    #[test]
    fn client_messages_roundtrip() {
        let msgs: Vec<ClientMsg<I>> = vec![
            ClientMsg::Hello { content_id: 0xDEAD_BEEF_0123, token: 77, ticket: None },
            ClientMsg::Hello { content_id: 1, token: 0, ticket: Some([0xA5; crate::auth::TICKET_LEN]) },
            ClientMsg::Desync { tick: 3000, local: u64::MAX, server: 5 },
            ClientMsg::Input { ack: 1234, client_ms: 99_999, first_tick: 1230, inputs: vec![[1, 2, 3, 4], [1, 2, 3, 4], [9, 9, 9, 9]] },
            ClientMsg::Input { ack: 0, client_ms: 0, first_tick: 0, inputs: vec![] },
            ClientMsg::SnapshotRequest,
            ClientMsg::SnapshotAck { id: 5, done: false, missing: vec![0, 7, 65_535] },
            ClientMsg::SnapshotAck { id: 5, done: true, missing: vec![] },
            ClientMsg::Bye,
        ];
        for m in msgs {
            assert_eq!(ClientMsg::<I>::decode(&m.encode()).unwrap(), m);
        }
    }

    #[test]
    fn server_messages_roundtrip() {
        let frames = vec![vec![[1, 0, 0, 0], [2, 0, 0, 0]], vec![[1, 0, 0, 0], [3, 0, 0, 0]], vec![[1, 0, 0, 0], [3, 0, 0, 0]]];
        let msgs: Vec<ServerMsg<I>> = vec![
            ServerMsg::Welcome(Welcome { slot: 1, players: 2, seed: 42, token: 9, tick_hz: 60, checksum_interval: 30, server_tick: 100_000 }),
            ServerMsg::Reject { reason: REJECT_FULL },
            ServerMsg::Frames { server_tick: 503, echo_ms: 12, first_tick: 500, frames, checksums: vec![(480, u64::MAX), (510, 3)] },
            ServerMsg::Frames { server_tick: 1, echo_ms: 0, first_tick: 0, frames: vec![], checksums: vec![] },
            ServerMsg::SnapshotChunk { id: 3, tick: 900, total_len: 5000, index: 4, payload: vec![7; CHUNK_SIZE] },
            ServerMsg::Private { tick: 77, data: vec![1, 2, 3, 250] },
            ServerMsg::Private { tick: 0, data: vec![] },
        ];
        for m in msgs {
            let bytes = m.encode();
            assert!(bytes.len() <= MAX_PACKET, "{} bytes", bytes.len());
            assert_eq!(ServerMsg::<I>::decode(&bytes, 2).unwrap(), m);
        }
    }

    #[test]
    fn repeated_inputs_compress() {
        let held: Vec<I> = vec![[5, 5, 0, 0]; 20];
        let m: ClientMsg<I> = ClientMsg::Input { ack: 100, client_ms: 1, first_tick: 100, inputs: held };
        // 20 raw inputs are 80 bytes; the compressed packet must be well below that.
        assert!(m.encode().len() < 20, "{} bytes", m.encode().len());
    }

    #[test]
    fn worst_case_frames_fit_in_a_packet() {
        for players in [2usize, 4, 8, 16] {
            let n = frames_per_packet::<I>(players);
            // Every input differs from the previous one: compression does not help at all.
            let frames: Vec<Vec<I>> =
                (0..n).map(|k| (0..players).map(|p| [k as u8, p as u8, 1, 2]).collect()).collect();
            let m = ServerMsg::Frames { server_tick: u32::MAX, echo_ms: u32::MAX, first_tick: u32::MAX, frames, checksums: vec![(u32::MAX, u64::MAX); 15] };
            assert!(m.encode().len() <= MAX_PACKET, "{players} players: {} bytes", m.encode().len());
        }
    }

    #[test]
    fn garbage_never_panics() {
        let mut rng = Rng::new(7, 7);
        for _ in 0..20_000 {
            let len = rng.below(64) as usize;
            let mut bytes: Vec<u8> = (0..len).map(|_| rng.next_u32() as u8).collect();
            // Put a valid header on half of them so the body decoders get tested too.
            if len >= 3 && rng.below(2) == 0 {
                bytes[0] = PROTOCOL_ID as u8;
                bytes[1] = (PROTOCOL_ID >> 8) as u8;
                bytes[2] = rng.below(7) as u8;
            }
            let _ = ClientMsg::<I>::decode(&bytes);
            let _ = ServerMsg::<I>::decode(&bytes, rng.below(17) as usize);
        }
    }

    #[test]
    fn state_compression_roundtrip_and_limits() {
        let data: Vec<u8> = (0..50_000u32).map(|i| (i / 97) as u8).collect();
        let packed = compress_state(&[], &data);
        assert!(packed.len() < data.len() / 4, "{} bytes", packed.len());
        assert_eq!(decompress_state(&[], &packed).unwrap(), data);
        assert_eq!(decompress_state(&[], &compress_state(&[], &[])).unwrap(), Vec::<u8>::new());

        // A header declaring a huge length is rejected without allocating.
        let mut bomb = packed.clone();
        bomb[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decompress_state(&[], &bomb).is_err());
        assert!(decompress_state(&[], &[1, 2]).is_err());
        assert!(decompress_state(&[], &packed[..packed.len() / 2]).is_err());
    }

    #[test]
    fn state_delta_skips_what_the_base_already_has() {
        // A large incompressible "level" plus a small, changing "dynamic" part.
        let mut rng = Rng::new(11, 1);
        let level: Vec<u8> = (0..200_000).map(|_| rng.below(256) as u8).collect();
        let base: Vec<u8> = [&[1u8, 2, 3, 4][..], &level, &[9u8; 100]].concat();
        // In the target the level is at a shifted offset, with different surroundings.
        let state: Vec<u8> = [&[5u8; 77][..], &level, &[6u8; 300], &level[..5000]].concat();
        let packed = compress_state(&base, &state);
        assert!(packed.len() < 600, "level was resent: {} bytes", packed.len());
        assert_eq!(decompress_state(&base, &packed).unwrap(), state);
        // Also works when there is no shared content.
        assert_eq!(decompress_state(&[], &compress_state(&[], &state)).unwrap(), state);
        // Decoding with the wrong base errors or yields different bytes; it never crashes.
        assert_ne!(decompress_state(&base[..1000], &packed).ok(), Some(state.clone()));

        // Corrupt delta streams are rejected: copy outside the base, a record with no progress, overflowing output.
        let wrap = |delta: &[u8]| lz4_flex::compress_prepend_size(delta);
        assert!(decompress_state(&base, &wrap(&[10, 0, 10, 0xff, 0xff, 0x7f])).is_err());
        assert!(decompress_state(&base, &wrap(&[10, 0, 0, 0])).is_err());
        assert!(decompress_state(&base, &wrap(&[4, 0, 10, 0])).is_err());
        assert!(decompress_state(&base, &wrap(&[4, 2, 1, 1])).is_err());
        for _ in 0..2000 {
            let junk: Vec<u8> = (0..rng.below(40)).map(|_| rng.below(256) as u8).collect();
            let _ = decompress_state(&base, &wrap(&junk));
        }
    }

    #[test]
    fn truncated_messages_are_rejected() {
        let m: ServerMsg<I> = ServerMsg::Frames {
            server_tick: 10,
            echo_ms: 1,
            first_tick: 8,
            frames: vec![vec![[1, 2, 3, 4], [5, 6, 7, 8]]; 2],
            checksums: vec![(8, 1)],
        };
        let bytes = m.encode();
        for cut in 0..bytes.len() - 1 {
            assert!(ServerMsg::<I>::decode(&bytes[..cut], 2).is_err(), "truncated at {cut} was accepted");
        }
        assert!(ClientMsg::<I>::decode(&[0, 0, 1]).is_err(), "wrong protocol id");
    }
}
