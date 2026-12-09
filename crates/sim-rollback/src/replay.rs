use bytemuck::Pod;
use sim_core::{Game, SessionConfig, Sim, SIM_VERSION};

const MAGIC: &[u8; 4] = b"SRPL";

/// A complete match: the initial configuration + the finalized inputs of every tick.
/// Since the simulation is deterministic, this is enough to reproduce the match.
#[derive(Clone, Debug, PartialEq)]
pub struct Replay<I> {
    pub config: SessionConfig,
    pub frames: Vec<Vec<I>>,
    /// `(tick, state digest)` pairs computed by the server while recording.
    pub checksums: Vec<(u32, u128)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReplayError {
    Malformed,
    /// The recording was made with a different simulation version.
    VersionMismatch { recorded: u32 },
    /// Playback diverged from the recorded digest at this tick.
    Diverged { tick: u32 },
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ReplayError> {
        if self.0.len() < n {
            return Err(ReplayError::Malformed);
        }
        let (h, t) = self.0.split_at(n);
        self.0 = t;
        Ok(h)
    }
    fn u32(&mut self) -> Result<u32, ReplayError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, ReplayError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

impl<I: Pod> Replay<I> {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&SIM_VERSION.to_le_bytes());
        out.extend_from_slice(&self.config.seed.to_le_bytes());
        out.extend_from_slice(&(self.config.players as u32).to_le_bytes());
        out.extend_from_slice(&(core::mem::size_of::<I>() as u32).to_le_bytes());
        out.extend_from_slice(&(self.frames.len() as u32).to_le_bytes());
        for f in &self.frames {
            out.extend_from_slice(bytemuck::cast_slice(f));
        }
        out.extend_from_slice(&(self.checksums.len() as u32).to_le_bytes());
        for (t, h) in &self.checksums {
            out.extend_from_slice(&t.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ReplayError> {
        let mut r = Reader(bytes);
        if r.take(4)? != MAGIC {
            return Err(ReplayError::Malformed);
        }
        let version = r.u32()?;
        if version != SIM_VERSION {
            return Err(ReplayError::VersionMismatch { recorded: version });
        }
        let seed = r.u64()?;
        let players = r.u32()?;
        let input_size = r.u32()? as usize;
        if players == 0 || players > 255 || input_size != core::mem::size_of::<I>() {
            return Err(ReplayError::Malformed);
        }
        let count = r.u32()? as usize;
        let frame_bytes = players as usize * input_size;
        // Verify the data actually exists before trusting the length field and allocating.
        if r.0.len() / frame_bytes.max(1) < count {
            return Err(ReplayError::Malformed);
        }
        let mut frames = Vec::with_capacity(count);
        for _ in 0..count {
            let raw = r.take(frame_bytes)?;
            frames.push(raw.chunks_exact(input_size).map(bytemuck::pod_read_unaligned::<I>).collect());
        }
        let n = r.u32()? as usize;
        if r.0.len() / 20 < n {
            return Err(ReplayError::Malformed);
        }
        let mut checksums = Vec::with_capacity(n);
        for _ in 0..n {
            let t = r.u32()?;
            let h = u128::from_le_bytes(r.take(16)?.try_into().unwrap());
            checksums.push((t, h));
        }
        Ok(Replay { config: SessionConfig { seed, players: players as u8 }, frames, checksums })
    }

    /// Plays the recording from the start and compares against the recorded digests. On success, returns the final state.
    pub fn verify<G: Game<Input = I>>(&self) -> Result<Sim<G>, ReplayError> {
        let mut sim = Sim::<G>::new(self.config);
        let mut expected = self.checksums.iter().peekable();
        for frame in &self.frames {
            if frame.len() != self.config.players as usize {
                return Err(ReplayError::Malformed);
            }
            sim.step(frame);
            while let Some((t, h)) = expected.peek() {
                if *t > sim.tick() {
                    break;
                }
                if *t == sim.tick() && *h != sim.hash() {
                    return Err(ReplayError::Diverged { tick: *t });
                }
                expected.next();
            }
        }
        Ok(sim)
    }
}
