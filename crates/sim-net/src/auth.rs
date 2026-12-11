//! Join ticket: a signed, time-limited authorization that the matchmaking service issues
//! to a player for a specific slot in a specific match.
//!
//! The game server knows nothing about player accounts; it only verifies the ticket's
//! signature with the secret key it shares with the matchmaking service. The signature is
//! a message authentication code computed with keyed BLAKE3.
//!
//! The ticket is not secret, but it authorizes whoever holds it, so it must only be sent
//! over an encrypted transport (e.g. QUIC).

pub const TICKET_LEN: usize = 8 + 1 + 8 + 8 + 32;

pub type TicketBytes = [u8; TICKET_LEN];

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct JoinTicket {
    pub match_id: u64,
    pub slot: u8,
    pub player_id: u64,
    /// Ticket expiry time (Unix seconds).
    pub expires_unix: u64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TicketError {
    BadSignature,
    WrongMatch,
    Expired,
}

/// The server's ticket verification settings.
#[derive(Copy, Clone)]
pub struct Auth {
    pub key: [u8; 32],
    pub match_id: u64,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The key is never written to logs.
        f.debug_struct("Auth").field("match_id", &self.match_id).finish_non_exhaustive()
    }
}

/// Encodes a ticket as hex text (for the command line and config files).
pub fn ticket_to_hex(ticket: &TicketBytes) -> String {
    ticket.iter().map(|b| format!("{b:02x}")).collect()
}

/// Inverse of `ticket_to_hex`; returns `None` if the length or a digit is invalid.
pub fn ticket_from_hex(hex: &str) -> Option<TicketBytes> {
    let hex = hex.trim();
    if hex.len() != TICKET_LEN * 2 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; TICKET_LEN];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

impl JoinTicket {
    fn body(&self) -> [u8; 25] {
        let mut b = [0u8; 25];
        b[..8].copy_from_slice(&self.match_id.to_le_bytes());
        b[8] = self.slot;
        b[9..17].copy_from_slice(&self.player_id.to_le_bytes());
        b[17..25].copy_from_slice(&self.expires_unix.to_le_bytes());
        b
    }

    pub fn sign(&self, key: &[u8; 32]) -> TicketBytes {
        let body = self.body();
        let mut out = [0u8; TICKET_LEN];
        out[..25].copy_from_slice(&body);
        out[25..].copy_from_slice(blake3::keyed_hash(key, &body).as_bytes());
        out
    }

    /// Verifies the signature, the match, and the expiry.
    pub fn verify(bytes: &TicketBytes, auth: &Auth, now_unix: u64) -> Result<JoinTicket, TicketError> {
        let ticket = Self::verify_any_age(bytes, auth)?;
        if now_unix > ticket.expires_unix {
            return Err(TicketError::Expired);
        }
        Ok(ticket)
    }

    /// Verifies the signature and the match but not the expiry. Only for a player returning to
    /// the slot they already hold (the server checks that separately): expiry limits joining a
    /// match, not staying in it.
    pub fn verify_any_age(bytes: &TicketBytes, auth: &Auth) -> Result<JoinTicket, TicketError> {
        let (body, mac) = bytes.split_at(25);
        // `blake3::Hash` comparison is constant-time.
        let expected = blake3::keyed_hash(&auth.key, body);
        let given = blake3::Hash::from_bytes(mac.try_into().unwrap());
        if expected != given {
            return Err(TicketError::BadSignature);
        }
        let ticket = JoinTicket {
            match_id: u64::from_le_bytes(body[..8].try_into().unwrap()),
            slot: body[8],
            player_id: u64::from_le_bytes(body[9..17].try_into().unwrap()),
            expires_unix: u64::from_le_bytes(body[17..25].try_into().unwrap()),
        };
        if ticket.match_id != auth.match_id {
            return Err(TicketError::WrongMatch);
        }
        Ok(ticket)
    }
}

/// Match result read from the server's own simulation. The backend accepts this record
/// only if its signature verifies with the match key; the scores come from the
/// authoritative server's simulation, not from a client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchResult {
    pub match_id: u64,
    /// Tick at which the result was read, and the state hash at that tick (re-verifiable via replay).
    pub tick: u32,
    pub final_hash: u128,
    /// `(player id, score)` in slot order; the id is 0 in a match without tickets.
    pub players: Vec<(u64, i64)>,
}

/// Separates the signature domain from tickets: a ticket signed with the same key cannot pass as a result.
const RESULT_DOMAIN: &[u8] = b"kk-result-v1";

impl MatchResult {
    fn body(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(RESULT_DOMAIN.len() + 32 + self.players.len() * 16);
        b.extend_from_slice(RESULT_DOMAIN);
        b.extend_from_slice(&self.match_id.to_le_bytes());
        b.extend_from_slice(&self.tick.to_le_bytes());
        b.extend_from_slice(&self.final_hash.to_le_bytes());
        b.extend_from_slice(&(self.players.len() as u32).to_le_bytes());
        for (id, score) in &self.players {
            b.extend_from_slice(&id.to_le_bytes());
            b.extend_from_slice(&score.to_le_bytes());
        }
        b
    }

    /// Keyed BLAKE3 signature (hex).
    pub fn signature(&self, key: &[u8; 32]) -> String {
        blake3::keyed_hash(key, &self.body()).to_hex().to_string()
    }

    /// Verifies the signature in constant time (the check the backend performs).
    pub fn verify(&self, key: &[u8; 32], signature_hex: &str) -> bool {
        blake3::Hash::from_hex(signature_hex.trim()).is_ok_and(|given| blake3::keyed_hash(key, &self.body()) == given)
    }

    /// Single-line JSON record to send to the backend.
    pub fn to_json(&self, key: &[u8; 32]) -> String {
        let players: Vec<String> =
            self.players.iter().map(|(id, score)| format!("{{\"player\":{id},\"score\":{score}}}")).collect();
        format!(
            "{{\"match\":{},\"tick\":{},\"hash\":\"{:032x}\",\"players\":[{}],\"sig\":\"{}\"}}",
            self.match_id,
            self.tick,
            self.final_hash,
            players.join(","),
            self.signature(key)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn valid_ticket_roundtrips() {
        let t = JoinTicket { match_id: 9, slot: 3, player_id: 0xABCD, expires_unix: 1000 };
        let bytes = t.sign(&KEY);
        let auth = Auth { key: KEY, match_id: 9 };
        assert_eq!(JoinTicket::verify(&bytes, &auth, 999), Ok(t));
        assert_eq!(JoinTicket::verify(&bytes, &auth, 1000), Ok(t));
    }

    #[test]
    fn tampering_wrong_key_wrong_match_and_expiry_are_rejected() {
        let t = JoinTicket { match_id: 9, slot: 3, player_id: 1, expires_unix: 1000 };
        let bytes = t.sign(&KEY);
        let auth = Auth { key: KEY, match_id: 9 };

        // Changing any byte breaks the signature (including slot changes and expiry extension).
        for i in 0..TICKET_LEN {
            let mut forged = bytes;
            forged[i] ^= 1;
            assert_eq!(JoinTicket::verify(&forged, &auth, 0), Err(TicketError::BadSignature), "byte {i}");
        }
        assert_eq!(
            JoinTicket::verify(&bytes, &Auth { key: [8; 32], match_id: 9 }, 0),
            Err(TicketError::BadSignature)
        );
        assert_eq!(JoinTicket::verify(&bytes, &Auth { key: KEY, match_id: 10 }, 0), Err(TicketError::WrongMatch));
        assert_eq!(JoinTicket::verify(&bytes, &auth, 1001), Err(TicketError::Expired));
        assert!(!format!("{auth:?}").contains('7'), "key leaked into logs");
    }

    #[test]
    fn results_are_signed_and_tamper_evident() {
        let r = MatchResult { match_id: 4, tick: 3600, final_hash: 0xABC, players: vec![(10, -2), (11, 0)] };
        let sig = r.signature(&KEY);
        assert!(r.verify(&KEY, &sig));
        assert!(!r.verify(&[8; 32], &sig));
        let mut forged = r.clone();
        forged.players[0].1 = 100;
        assert!(!forged.verify(&KEY, &sig), "score cannot be altered");
        let json = r.to_json(&KEY);
        assert!(json.starts_with("{\"match\":4,") && json.contains(&sig), "{json}");
        // A ticket signature does not pass as a result signature.
        let ticket = JoinTicket { match_id: 4, slot: 0, player_id: 10, expires_unix: 1 }.sign(&KEY);
        assert!(!r.verify(&KEY, &blake3::Hash::from_bytes(ticket[25..].try_into().unwrap()).to_hex()));
    }
}
