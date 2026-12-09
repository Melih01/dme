//! Password hashing (Argon2id), session tokens, guest account linking and server keys.

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use std::path::Path;

/// OWASP's Argon2id recommendation: 19 MiB memory, 2 iterations, 1 lane. One hash takes
/// ~20–40 ms; at most `HASH_CONCURRENCY` hashes are computed at once (memory and CPU bound).
fn argon2() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::new(19 * 1024, 2, 1, None).expect("valid Argon2 parameters"))
}

pub const HASH_CONCURRENCY: usize = 2;

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("the operating system failed to generate random bytes");
    b
}

/// Hashes a password with Argon2id (PHC format; includes the salt and parameters).
pub fn hash_password(password: &str) -> String {
    let salt = SaltString::encode_b64(&random_bytes::<16>()).expect("16-byte salt");
    argon2().hash_password(password.as_bytes(), &salt).expect("Argon2 hash").to_string()
}

/// A dummy hash verified when the user does not exist, so the same time is spent (username
/// guesses cannot be confirmed through timing).
pub fn dummy_hash() -> &'static str {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DUMMY.get_or_init(|| hash_password("this password belongs to no account"))
}

pub fn verify_password(password: &str, phc: &str) -> bool {
    PasswordHash::new(phc).is_ok_and(|h| argon2().verify_password(password.as_bytes(), &h).is_ok())
}

/// A new session token: 32 random bytes (hex for the client); only its hash is stored.
pub fn new_token() -> (String, [u8; 32]) {
    let raw = random_bytes::<32>();
    (hex(&raw), *blake3::hash(&raw).as_bytes())
}

/// Hash of a client-supplied token; `None` if it is malformed.
pub fn token_hash(token: &str) -> Option<[u8; 32]> {
    let raw: [u8; 32] = unhex(token.trim())?.try_into().ok()?;
    Some(*blake3::hash(&raw).as_bytes())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

/// A game server's result signing key: the same as the lobby's ticket key, derived from the
/// private key of the server's QUIC identity (`<prefix>.key.der`).
pub fn server_key(identity_prefix: &Path) -> std::io::Result<[u8; 32]> {
    let mut path = identity_prefix.as_os_str().to_owned();
    path.push(".key.der");
    let key = std::fs::read(&path)?;
    Ok(sim_platform::lobby::ticket_key(&sim_quic::Identity { certificate: Vec::new(), key }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_hash_and_verify() {
        let h = hash_password("correct horse battery staple");
        assert!(h.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(verify_password("correct horse battery staple", &h));
        assert!(!verify_password("correct horse battery stable", &h));
        assert!(!verify_password("x", "corrupt"));
        assert_ne!(h, hash_password("correct horse battery staple"), "every hash has a different salt");
    }

    #[test]
    fn tokens_round_trip_through_their_hash() {
        let (token, hash) = new_token();
        assert_eq!(token.len(), 64);
        assert_eq!(token_hash(&token), Some(hash));
        assert_eq!(token_hash("zz"), None);
        assert_eq!(token_hash(&token[..62]), None);
    }
}
