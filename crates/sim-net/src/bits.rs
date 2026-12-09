//! Bit-level writer and reader. The reader operates on untrusted data: reading out of
//! bounds returns an error instead of panicking.

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DecodeError;

#[derive(Default)]
pub struct BitWriter {
    buf: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes the low `bits` bits of `value` (`bits` ≤ 64).
    pub fn bits(&mut self, value: u64, bits: u32) {
        debug_assert!(bits <= 64);
        let mut value = value;
        let mut bits = bits;
        while bits > 0 {
            let take = bits.min(32);
            let chunk = value & ((1u64 << take) - 1);
            self.acc |= chunk << self.n;
            self.n += take;
            while self.n >= 8 {
                self.buf.push(self.acc as u8);
                self.acc >>= 8;
                self.n -= 8;
            }
            value = if take == 64 { 0 } else { value >> take };
            bits -= take;
        }
    }

    pub fn bool(&mut self, v: bool) {
        self.bits(v as u64, 1);
    }

    pub fn u8(&mut self, v: u8) {
        self.bits(v as u64, 8);
    }

    pub fn u16(&mut self, v: u16) {
        self.bits(v as u64, 16);
    }

    pub fn u32(&mut self, v: u32) {
        self.bits(v as u64, 32);
    }

    pub fn u64(&mut self, v: u64) {
        self.bits(v, 64);
    }

    /// Variable-length integer in 7-bit groups; short for small values.
    pub fn varint(&mut self, mut v: u64) {
        loop {
            let group = v & 0x7f;
            v >>= 7;
            self.bool(v != 0);
            self.bits(group, 7);
            if v == 0 {
                break;
            }
        }
    }

    pub fn bytes(&mut self, data: &[u8]) {
        for b in data {
            self.u8(*b);
        }
    }

    /// Number of bytes written so far (a partial byte rounds up).
    pub fn len(&self) -> usize {
        self.buf.len() + (self.n > 0) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.buf.push(self.acc as u8);
        }
        self.buf
    }
}

pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0 }
    }

    pub fn bits(&mut self, bits: u32) -> Result<u64, DecodeError> {
        debug_assert!(bits <= 64);
        if self.pos + bits as usize > self.data.len() * 8 {
            return Err(DecodeError);
        }
        let mut out = 0u64;
        let mut got = 0;
        while got < bits {
            let byte = self.data[self.pos / 8] as u64;
            let offset = (self.pos % 8) as u32;
            let take = (8 - offset).min(bits - got);
            let chunk = (byte >> offset) & ((1 << take) - 1);
            out |= chunk << got;
            got += take;
            self.pos += take as usize;
        }
        Ok(out)
    }

    pub fn bool(&mut self) -> Result<bool, DecodeError> {
        Ok(self.bits(1)? == 1)
    }

    pub fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.bits(8)? as u8)
    }

    pub fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(self.bits(16)? as u16)
    }

    pub fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(self.bits(32)? as u32)
    }

    pub fn u64(&mut self) -> Result<u64, DecodeError> {
        self.bits(64)
    }

    pub fn varint(&mut self) -> Result<u64, DecodeError> {
        let mut out = 0u64;
        let mut shift = 0;
        loop {
            let more = self.bool()?;
            let group = self.bits(7)?;
            if shift >= 64 {
                return Err(DecodeError);
            }
            out |= group << shift;
            shift += 7;
            if !more {
                return Ok(out);
            }
        }
    }

    /// A varint that fits in 32 bits; an overflowing value is an error.
    pub fn varint32(&mut self) -> Result<u32, DecodeError> {
        u32::try_from(self.varint()?).map_err(|_| DecodeError)
    }

    pub fn bytes(&mut self, out: &mut [u8]) -> Result<(), DecodeError> {
        for b in out {
            *b = self.u8()?;
        }
        Ok(())
    }

    /// Number of unread bits.
    pub fn remaining_bits(&self) -> usize {
        self.data.len() * 8 - self.pos
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_mixed() {
        let mut w = BitWriter::new();
        w.bool(true);
        w.bits(0b101, 3);
        w.u8(0xAB);
        w.varint(0);
        w.varint(127);
        w.varint(128);
        w.varint(u64::MAX);
        w.u64(0x0123_4567_89AB_CDEF);
        w.bits(u64::MAX, 64);
        w.bytes(&[1, 2, 3]);
        w.u16(0xBEEF);
        w.bool(false);
        let buf = w.finish();

        let mut r = BitReader::new(&buf);
        assert!(r.bool().unwrap());
        assert_eq!(r.bits(3).unwrap(), 0b101);
        assert_eq!(r.u8().unwrap(), 0xAB);
        assert_eq!(r.varint().unwrap(), 0);
        assert_eq!(r.varint().unwrap(), 127);
        assert_eq!(r.varint().unwrap(), 128);
        assert_eq!(r.varint().unwrap(), u64::MAX);
        assert_eq!(r.u64().unwrap(), 0x0123_4567_89AB_CDEF);
        assert_eq!(r.bits(64).unwrap(), u64::MAX);
        let mut b = [0u8; 3];
        r.bytes(&mut b).unwrap();
        assert_eq!(b, [1, 2, 3]);
        assert_eq!(r.u16().unwrap(), 0xBEEF);
        assert!(!r.bool().unwrap());
        assert!(r.remaining_bits() < 8);
    }

    #[test]
    fn reading_past_end_fails() {
        let mut r = BitReader::new(&[0xFF]);
        assert_eq!(r.bits(8).unwrap(), 0xFF);
        assert_eq!(r.bool(), Err(DecodeError));
        // Unterminated varint.
        let mut r = BitReader::new(&[0xFF; 20]);
        assert_eq!(r.varint(), Err(DecodeError));
        assert_eq!(BitReader::new(&[]).u32(), Err(DecodeError));
    }

    #[test]
    fn small_values_are_small() {
        let mut w = BitWriter::new();
        w.varint(5);
        assert_eq!(w.finish().len(), 1);
    }
}
