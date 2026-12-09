//! Guest accounts and friendships (persistent).
//!
//! A guest account is bound to a 32-byte secret the client generates on first launch: the secret
//! stays on the device and the server keeps only its hash. Whoever knows the secret owns the
//! account; if the secret is lost, so is the account (linking an email or platform account is
//! not supported yet).
//!
//! Every account has a random 40-bit id; the friend code is that id written as 8 Crockford
//! base32 digits (`K7Q2-M9XA`). The code is not secret; it only serves to find the account.
//!
//! The store file is plain text and is rewritten in full on every save (temporary file + rename,
//! so no half-written file is ever left behind):
//!
//! ```text
//! A <id> <secret hash hex> <created unix> <name hex>
//! F <id> <id>                friendship (bidirectional)
//! R <sender> <recipient>     pending friend request
//! ```

use sim_math::Rng;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Maximum number of friends per account.
pub const MAX_FRIENDS: usize = 30;
/// Maximum pending incoming requests per account; further requests are refused once full.
pub const MAX_INCOMING: usize = 10;
/// Maximum pending outgoing requests per account.
pub const MAX_OUTGOING: usize = 10;
/// Maximum display name length in bytes (UTF-8).
pub const MAX_NAME: usize = 20;
/// Default name of a new guest account: "Guest " + the last four digits of the friend code.
pub const GUEST_PREFIX: &str = "Guest ";
/// Maximum number of results returned by a player search.
pub const SEARCH_RESULTS: usize = 10;
/// Minimum number of characters in a search query.
pub const SEARCH_MIN_CHARS: usize = 2;
/// Ids are below this value (40 bits = 8 base32 digits).
const ID_LIMIT: u64 = 1 << 40;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Result of an account operation; carried as a single byte in the network protocol.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok = 0,
    NotFound = 1,
    InvalidName = 2,
    Yourself = 3,
    AlreadyFriends = 4,
    /// The friend or request limit has been reached.
    Full = 5,
    /// Request sent; the players become friends once the other side accepts.
    RequestSent = 6,
    /// The other side had already sent a request: the players are now friends.
    BecameFriends = 7,
    /// The name belongs to another player (case-insensitive).
    NameTaken = 8,
    /// The account store (backend) is unreachable right now; the player should retry shortly.
    Unavailable = 9,
    /// A player with an active sanction cannot delete their account.
    Sanctioned = 10,
    /// No reply yet (backend store). Never sent over the network: the lobby does not
    /// acknowledge the command, the client retries, and the result is reported once it arrives.
    Pending = 255,
}

impl Outcome {
    /// Decodes a byte received from the network or the backend; unknown values yield `None`.
    pub fn from_u8(v: u8) -> Option<Outcome> {
        use Outcome::*;
        [Ok, NotFound, InvalidName, Yourself, AlreadyFriends, Full, RequestSent, BecameFriends, NameTaken, Unavailable, Sanctioned]
            .into_iter()
            .find(|o| *o as u8 == v)
    }
}

/// Result of a guest login.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Login {
    Player(u64),
    /// No account exists for the secret (and creating one was not requested).
    NotFound,
    /// The account is banned and may not enter the lobby.
    Banned,
    /// Waiting for a reply; asked again when the client retries.
    Pending,
    /// The name requested for the new account is taken; no account was created.
    NameTaken,
    /// The name requested for the new account is invalid (`clean_name`); no account was created.
    InvalidName,
}

/// Effect of a backend sanction in the lobby (`sanctions`: `ban` and `matchmaking`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Block {
    None,
    /// May enter the lobby and talk to friends, but may not join matches (queue or room).
    Matchmaking,
    /// May not enter the lobby at all.
    Banned,
}

/// The lobby's account store: guest accounts, player names, friendships and sanctions.
///
/// There are two implementations: the file-backed `Accounts` (development and tests) and
/// `remote::RemoteAccounts`, which writes to the PostgreSQL backend (the `dme-api` internal
/// endpoint; production). Reads (`name`, `friends`, ...) are always answered immediately from
/// memory; the lobby loop never blocks on a call. With the backend, writes return `Pending` until
/// the reply arrives; the lobby repeats the same call each time the client retries the command
/// and picks up the result once it is available.
pub trait AccountStore: Send {
    /// The account for the secret; if there is none and `create` is set, a new account is
    /// created. If `name` is given the new account gets that name (`NameTaken` if taken,
    /// `InvalidName` if invalid, and no account is created); otherwise it is "Guest XXXX".
    /// `name` is ignored for an existing account.
    fn login(&mut self, secret: &[u8; 32], create: bool, name: Option<&str>, rng: &mut Rng, now_unix: u64) -> Login;
    /// Deletes the account and all its relations (friendships, requests). A player with an
    /// active sanction cannot delete (`Sanctioned`).
    fn delete_account(&mut self, id: u64) -> Outcome;
    fn name(&self, id: u64) -> &str;
    fn set_name(&mut self, id: u64, name: &str) -> Outcome;
    /// Sends a friend request by player name.
    fn request_friend_by_name(&mut self, from: u64, name: &str) -> Outcome;
    /// Players whose names resemble the query, as (id, name), best match first; at most
    /// `SEARCH_RESULTS`, excluding the searcher and banned players. `InvalidName` if the query
    /// fails `search_key`; `Pending` while waiting for the backend.
    fn search(&mut self, from: u64, query: &str) -> Result<Vec<(u64, String)>, Outcome>;
    fn request_friend(&mut self, from: u64, to: u64) -> Outcome;
    fn accept(&mut self, me: u64, from: u64) -> Outcome;
    fn remove(&mut self, me: u64, other: u64) -> Outcome;
    fn friends(&self, id: u64) -> Vec<u64>;
    fn incoming(&self, id: u64) -> Vec<u64>;
    fn outgoing(&self, id: u64) -> Vec<u64>;
    fn are_friends(&self, a: u64, b: u64) -> bool;
    /// The player's sanction; the file store has no sanctions.
    fn block(&self, _id: u64) -> Block {
        Block::None
    }
    /// Number of accounts held in memory.
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Called on every lobby loop iteration: applies replies and writes changes.
    /// `online` lists the players of the lobby's sessions (the cache is kept for them).
    fn update(&mut self, now_ms: u64, online: &[u64]) -> std::io::Result<()>;
    /// Writes pending changes immediately (on shutdown).
    fn save(&mut self) -> std::io::Result<()>;
}

/// Comparison form of a name: leading/trailing whitespace is trimmed and letters are lowercased.
/// Adding friends by name and name uniqueness use this form ("Zoe" and "zoe" are the same name).
/// The dotted capital I (U+0130) lowercases to "i" + combining dot above (U+0307); the dot is
/// dropped so that e.g. "AL\u{130}CE" also becomes "alice".
pub fn name_key(name: &str) -> String {
    name.trim().to_lowercase().replace('\u{307}', "")
}

/// Comparison form of a search query (`name_key`); `None` if shorter than `SEARCH_MIN_CHARS`
/// characters or longer than `MAX_NAME` bytes.
pub fn search_key(query: &str) -> Option<String> {
    let key = name_key(query);
    (key.chars().count() >= SEARCH_MIN_CHARS && key.len() <= MAX_NAME).then_some(key)
}

/// Trigram set of a name (like PostgreSQL `pg_trgm`: two spaces are prepended, one appended).
fn trigrams(key: &str) -> BTreeSet<[char; 3]> {
    let mut out = BTreeSet::new();
    for word in key.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        let chars: Vec<char> = "  ".chars().chain(word.chars()).chain(" ".chars()).collect();
        for w in chars.windows(3) {
            out.insert([w[0], w[1], w[2]]);
        }
    }
    out
}

/// Similarity of two names, 0..1 (shared trigrams / all trigrams; same as `pg_trgm.similarity`).
pub fn name_similarity(a: &str, b: &str) -> f32 {
    let (x, y) = (trigrams(&name_key(a)), trigrams(&name_key(b)));
    let union = x.union(&y).count();
    if union == 0 {
        return 0.0;
    }
    x.intersection(&y).count() as f32 / union as f32
}

/// Rank of a search hit (lower first): exact match, prefix, substring, similar spelling.
/// `None` if not similar. The backend uses the same ordering.
pub fn search_rank(name: &str, query_key: &str) -> Option<(u8, u32)> {
    let key = name_key(name);
    if key == query_key {
        return Some((0, 0));
    }
    if key.starts_with(query_key) {
        return Some((1, 0));
    }
    if key.contains(query_key) {
        return Some((2, 0));
    }
    let s = name_similarity(&key, query_key);
    (s >= 0.3).then_some((3, ((1.0 - s) * 1000.0) as u32))
}

/// Converts an id to a friend code: `K7Q2-M9XA`.
pub fn friend_code(id: u64) -> String {
    let mut out = String::with_capacity(9);
    for i in (0..8).rev() {
        out.push(ALPHABET[((id >> (i * 5)) & 31) as usize] as char);
        if i == 4 {
            out.push('-');
        }
    }
    out
}

/// Converts a friend code to an id. Case, dashes and spaces are ignored; commonly confused
/// characters (O → 0, I/L → 1) are corrected.
pub fn parse_friend_code(code: &str) -> Option<u64> {
    let mut id = 0u64;
    let mut digits = 0;
    for c in code.chars() {
        let c = match c.to_ascii_uppercase() {
            '-' | ' ' => continue,
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        let v = ALPHABET.iter().position(|&a| a as char == c)? as u64;
        id = (id << 5) | v;
        digits += 1;
    }
    (digits == 8).then_some(id)
}

/// Validates and trims a display name; `None` if invalid.
pub fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    let ok = !name.is_empty() && name.len() <= MAX_NAME && !name.chars().any(|c| c.is_control());
    ok.then(|| name.to_string())
}

/// Stored hash of the secret (the server never stores the secret itself).
pub fn secret_hash(secret: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key("sim platform guest secret v1", secret)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

struct Account {
    hash: [u8; 32],
    name: String,
    created_unix: u64,
    friends: BTreeSet<u64>,
    /// Requests received by this account (senders).
    incoming: BTreeSet<u64>,
    /// Requests sent by this account (recipients).
    outgoing: BTreeSet<u64>,
}

/// Account store. If `path` is set, changes are written to the file by `save`.
pub struct Accounts {
    accounts: BTreeMap<u64, Account>,
    by_hash: HashMap<[u8; 32], u64>,
    /// `name_key(name)` → id. Names are unique; friends are looked up by name, but relations are
    /// stored by id so friendships survive a rename.
    by_name: HashMap<String, u64>,
    path: Option<PathBuf>,
    dirty: bool,
    last_save_ms: u64,
}

/// Pairs of ids.
pub type Pairs = Vec<(u64, u64)>;

/// Record of an account in the file (`dme-api import-accounts` imports it into PostgreSQL).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountRecord {
    pub id: u64,
    pub secret_hash: [u8; 32],
    pub name: String,
    pub created_unix: u64,
}

impl Accounts {
    /// In-memory store without a file (for tests).
    pub fn in_memory() -> Self {
        Accounts { accounts: BTreeMap::new(), by_hash: HashMap::new(), by_name: HashMap::new(), path: None, dirty: false, last_save_ms: 0 }
    }

    /// Loads the store file; starts empty if the file does not exist. Fails on a corrupt line:
    /// overwriting a corrupt file would destroy accounts.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let mut store = Accounts { path: Some(path.to_path_buf()), ..Accounts::in_memory() };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(e) => return Err(e),
        };
        for (n, line) in text.lines().enumerate() {
            if !store.load_line(line) {
                return Err(std::io::Error::other(format!("{}: could not parse line {}", path.display(), n + 1)));
            }
        }
        Ok(store)
    }

    fn load_line(&mut self, line: &str) -> bool {
        let parts: Vec<&str> = line.split(' ').collect();
        let id = |s: &str| s.parse::<u64>().ok();
        match parts.as_slice() {
            [] | [""] => true,
            ["A", i, h, c, n] => {
                let (Some(i), Some(h), Some(c), Some(n)) = (id(i), unhex(h), id(c), unhex(n)) else { return false };
                let (Ok(hash), Ok(mut name)) = (<[u8; 32]>::try_from(h), String::from_utf8(n)) else { return false };
                // Files from before names were unique may contain the same name on two accounts:
                // the later account reverts to a guest name (its friendships are kept, being
                // stored by id).
                if self.by_name.contains_key(&name_key(&name)) {
                    name = self.unique_guest_name(i);
                    self.dirty = true;
                }
                self.by_name.insert(name_key(&name), i);
                self.by_hash.insert(hash, i);
                self.accounts.insert(
                    i,
                    Account {
                        hash,
                        name,
                        created_unix: c,
                        friends: BTreeSet::new(),
                        incoming: BTreeSet::new(),
                        outgoing: BTreeSet::new(),
                    },
                );
                true
            }
            ["F", a, b] => {
                let (Some(a), Some(b)) = (id(a), id(b)) else { return false };
                if !self.accounts.contains_key(&a) || !self.accounts.contains_key(&b) {
                    return false;
                }
                self.accounts.get_mut(&a).unwrap().friends.insert(b);
                self.accounts.get_mut(&b).unwrap().friends.insert(a);
                true
            }
            ["R", a, b] => {
                let (Some(a), Some(b)) = (id(a), id(b)) else { return false };
                if !self.accounts.contains_key(&a) || !self.accounts.contains_key(&b) {
                    return false;
                }
                self.accounts.get_mut(&a).unwrap().outgoing.insert(b);
                self.accounts.get_mut(&b).unwrap().incoming.insert(a);
                true
            }
            _ => false,
        }
    }

    /// Writes to the file if anything changed.
    pub fn save(&mut self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            self.dirty = false;
            return Ok(());
        };
        if !self.dirty {
            return Ok(());
        }
        let mut text = String::new();
        for (id, a) in &self.accounts {
            text.push_str(&format!("A {id} {} {} {}\n", hex(&a.hash), a.created_unix, hex(a.name.as_bytes())));
        }
        for (id, a) in &self.accounts {
            for f in a.friends.iter().filter(|f| *f > id) {
                text.push_str(&format!("F {id} {f}\n"));
            }
            for to in &a.outgoing {
                text.push_str(&format!("R {id} {to}\n"));
            }
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        self.dirty = false;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    /// All accounts, in id order.
    pub fn records(&self) -> Vec<AccountRecord> {
        self.accounts
            .iter()
            .map(|(id, a)| AccountRecord { id: *id, secret_hash: a.hash, name: a.name.clone(), created_unix: a.created_unix })
            .collect()
    }

    /// Friendships (each pair once, smaller id first) and pending requests (sender, recipient).
    pub fn relations(&self) -> (Pairs, Pairs) {
        let mut friends = Vec::new();
        let mut requests = Vec::new();
        for (id, a) in &self.accounts {
            friends.extend(a.friends.iter().filter(|f| *f > id).map(|f| (*id, *f)));
            requests.extend(a.outgoing.iter().map(|to| (*id, *to)));
        }
        (friends, requests)
    }

    /// Finds the account for the secret; if there is none and `create` is set, creates a new guest account.
    pub fn login(&mut self, secret: &[u8; 32], create: bool, rng: &mut Rng, now_unix: u64) -> Option<u64> {
        match self.login_named(secret, create, None, rng, now_unix) {
            Login::Player(id) => Some(id),
            _ => None,
        }
    }

    /// `login` with a name for the new account (see `AccountStore::login`).
    pub fn login_named(&mut self, secret: &[u8; 32], create: bool, name: Option<&str>, rng: &mut Rng, now_unix: u64) -> Login {
        let hash = secret_hash(secret);
        if let Some(id) = self.by_hash.get(&hash) {
            return Login::Player(*id);
        }
        if !create {
            return Login::NotFound;
        }
        let chosen = match name.map(clean_name) {
            None => None,
            Some(None) => return Login::InvalidName,
            Some(Some(n)) if self.by_name.contains_key(&name_key(&n)) => return Login::NameTaken,
            Some(Some(n)) => Some(n),
        };
        let id = loop {
            let id = rng.next_u64() % ID_LIMIT;
            if id != 0 && !self.accounts.contains_key(&id) {
                break id;
            }
        };
        let name = chosen.unwrap_or_else(|| self.unique_guest_name(id));
        self.by_name.insert(name_key(&name), id);
        let account = Account {
            hash,
            name,
            created_unix: now_unix,
            friends: BTreeSet::new(),
            incoming: BTreeSet::new(),
            outgoing: BTreeSet::new(),
        };
        self.accounts.insert(id, account);
        self.by_hash.insert(hash, id);
        self.dirty = true;
        Login::Player(id)
    }

    /// Deletes the account; friendships and requests are removed from the other side too.
    pub fn delete(&mut self, id: u64) -> Outcome {
        let Some(a) = self.accounts.remove(&id) else { return Outcome::NotFound };
        self.by_hash.remove(&a.hash);
        if self.by_name.get(&name_key(&a.name)) == Some(&id) {
            self.by_name.remove(&name_key(&a.name));
        }
        for other in a.friends.iter().chain(&a.incoming).chain(&a.outgoing) {
            if let Some(o) = self.accounts.get_mut(other) {
                o.friends.remove(&id);
                o.incoming.remove(&id);
                o.outgoing.remove(&id);
            }
        }
        self.dirty = true;
        Outcome::Ok
    }

    pub fn exists(&self, id: u64) -> bool {
        self.accounts.contains_key(&id)
    }

    pub fn name(&self, id: u64) -> &str {
        self.accounts.get(&id).map_or("?", |a| a.name.as_str())
    }

    pub fn set_name(&mut self, id: u64, name: &str) -> Outcome {
        let Some(name) = clean_name(name) else { return Outcome::InvalidName };
        if self.by_name.get(&name_key(&name)).is_some_and(|owner| *owner != id) {
            return Outcome::NameTaken;
        }
        let Some(a) = self.accounts.get_mut(&id) else { return Outcome::NotFound };
        if a.name != name {
            self.by_name.remove(&name_key(&a.name));
            self.by_name.insert(name_key(&name), id);
            a.name = name;
            self.dirty = true;
        }
        Outcome::Ok
    }

    /// The account with the given player name (case and surrounding whitespace are ignored).
    pub fn find_by_name(&self, name: &str) -> Option<u64> {
        self.by_name.get(&name_key(name)).copied()
    }

    /// Players whose names resemble the query (see `AccountStore::search`).
    pub fn search(&self, from: u64, query: &str) -> Option<Vec<(u64, String)>> {
        let q = search_key(query)?;
        let mut hits: Vec<((u8, u32), usize, &str, u64)> = self
            .accounts
            .iter()
            .filter(|(id, _)| **id != from)
            .filter_map(|(id, a)| search_rank(&a.name, &q).map(|r| (r, a.name.len(), a.name.as_str(), *id)))
            .collect();
        hits.sort();
        Some(hits.into_iter().take(SEARCH_RESULTS).map(|(_, _, name, id)| (id, name.to_string())).collect())
    }

    /// Name for a new guest: "Guest " + the last four digits of the friend code; if taken, the
    /// whole code, and if that is taken too, a number is appended.
    fn unique_guest_name(&self, id: u64) -> String {
        let code = friend_code(id).replace('-', "");
        let free = |n: &String| !self.by_name.contains_key(&name_key(n));
        let short = format!("{GUEST_PREFIX}{}", &code[4..]);
        if free(&short) {
            return short;
        }
        let long = format!("{GUEST_PREFIX}{code}");
        (1..).map(|i| if i == 1 { long.clone() } else { format!("{long}{i}") }).find(free).unwrap()
    }

    pub fn friends(&self, id: u64) -> impl Iterator<Item = u64> + '_ {
        self.accounts.get(&id).into_iter().flat_map(|a| a.friends.iter().copied())
    }

    pub fn incoming(&self, id: u64) -> impl Iterator<Item = u64> + '_ {
        self.accounts.get(&id).into_iter().flat_map(|a| a.incoming.iter().copied())
    }

    pub fn outgoing(&self, id: u64) -> impl Iterator<Item = u64> + '_ {
        self.accounts.get(&id).into_iter().flat_map(|a| a.outgoing.iter().copied())
    }

    pub fn are_friends(&self, a: u64, b: u64) -> bool {
        self.accounts.get(&a).is_some_and(|x| x.friends.contains(&b))
    }

    /// Account `from` sends a friend request to account `to`. If the other side has already
    /// sent a request, the two become friends immediately.
    pub fn request_friend(&mut self, from: u64, to: u64) -> Outcome {
        if from == to {
            return Outcome::Yourself;
        }
        let (Some(a), Some(b)) = (self.accounts.get(&from), self.accounts.get(&to)) else { return Outcome::NotFound };
        if a.friends.contains(&to) {
            return Outcome::AlreadyFriends;
        }
        if a.incoming.contains(&to) {
            return self.accept(from, to);
        }
        if a.outgoing.contains(&to) {
            return Outcome::RequestSent;
        }
        if a.friends.len() >= MAX_FRIENDS || a.outgoing.len() >= MAX_OUTGOING || b.incoming.len() >= MAX_INCOMING {
            return Outcome::Full;
        }
        self.accounts.get_mut(&from).unwrap().outgoing.insert(to);
        self.accounts.get_mut(&to).unwrap().incoming.insert(from);
        self.dirty = true;
        Outcome::RequestSent
    }

    /// `me` accepts the request from account `from`.
    pub fn accept(&mut self, me: u64, from: u64) -> Outcome {
        let (Some(a), Some(b)) = (self.accounts.get(&me), self.accounts.get(&from)) else { return Outcome::NotFound };
        if a.friends.contains(&from) {
            return Outcome::AlreadyFriends;
        }
        if !a.incoming.contains(&from) {
            return Outcome::NotFound;
        }
        if a.friends.len() >= MAX_FRIENDS || b.friends.len() >= MAX_FRIENDS {
            return Outcome::Full;
        }
        for (x, y) in [(me, from), (from, me)] {
            let acc = self.accounts.get_mut(&x).unwrap();
            acc.incoming.remove(&y);
            acc.outgoing.remove(&y);
            acc.friends.insert(y);
        }
        self.dirty = true;
        Outcome::BecameFriends
    }

    /// Removes the friendship or a pending request in either direction (this is also how a request is declined).
    pub fn remove(&mut self, me: u64, other: u64) -> Outcome {
        if !self.accounts.contains_key(&me) || !self.accounts.contains_key(&other) {
            return Outcome::NotFound;
        }
        let mut changed = false;
        for (x, y) in [(me, other), (other, me)] {
            let acc = self.accounts.get_mut(&x).unwrap();
            changed |= acc.friends.remove(&y) | acc.incoming.remove(&y) | acc.outgoing.remove(&y);
        }
        self.dirty |= changed;
        if changed {
            Outcome::Ok
        } else {
            Outcome::NotFound
        }
    }
}

impl AccountStore for Accounts {
    fn login(&mut self, secret: &[u8; 32], create: bool, name: Option<&str>, rng: &mut Rng, now_unix: u64) -> Login {
        Accounts::login_named(self, secret, create, name, rng, now_unix)
    }

    fn delete_account(&mut self, id: u64) -> Outcome {
        Accounts::delete(self, id)
    }

    fn name(&self, id: u64) -> &str {
        Accounts::name(self, id)
    }

    fn set_name(&mut self, id: u64, name: &str) -> Outcome {
        Accounts::set_name(self, id, name)
    }

    fn search(&mut self, from: u64, query: &str) -> Result<Vec<(u64, String)>, Outcome> {
        Accounts::search(self, from, query).ok_or(Outcome::InvalidName)
    }

    fn request_friend_by_name(&mut self, from: u64, name: &str) -> Outcome {
        match self.find_by_name(name) {
            Some(to) => Accounts::request_friend(self, from, to),
            None => Outcome::NotFound,
        }
    }

    fn request_friend(&mut self, from: u64, to: u64) -> Outcome {
        Accounts::request_friend(self, from, to)
    }

    fn accept(&mut self, me: u64, from: u64) -> Outcome {
        Accounts::accept(self, me, from)
    }

    fn remove(&mut self, me: u64, other: u64) -> Outcome {
        Accounts::remove(self, me, other)
    }

    fn friends(&self, id: u64) -> Vec<u64> {
        Accounts::friends(self, id).collect()
    }

    fn incoming(&self, id: u64) -> Vec<u64> {
        Accounts::incoming(self, id).collect()
    }

    fn outgoing(&self, id: u64) -> Vec<u64> {
        Accounts::outgoing(self, id).collect()
    }

    fn are_friends(&self, a: u64, b: u64) -> bool {
        Accounts::are_friends(self, a, b)
    }

    fn len(&self) -> usize {
        Accounts::len(self)
    }

    /// Changes are written to disk at most once per second.
    fn update(&mut self, now_ms: u64, _online: &[u64]) -> std::io::Result<()> {
        if now_ms.saturating_sub(self.last_save_ms) >= 1_000 {
            self.last_save_ms = now_ms;
            Accounts::save(self)?;
        }
        Ok(())
    }

    fn save(&mut self) -> std::io::Result<()> {
        Accounts::save(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_bytes_roundtrip() {
        for v in 0..=255u8 {
            if let Some(o) = Outcome::from_u8(v) {
                assert_eq!(o as u8, v);
            }
        }
        assert_eq!(Outcome::from_u8(9), Some(Outcome::Unavailable));
        assert_eq!(Outcome::from_u8(Outcome::Pending as u8), None, "pending never arrives over the network");
    }

    #[test]
    fn records_and_relations_cover_the_file() {
        let mut store = Accounts::in_memory();
        let mut rng = Rng::new(9, 9);
        let a = store.login(&[1; 32], true, &mut rng, 5).unwrap();
        let b = store.login(&[2; 32], true, &mut rng, 6).unwrap();
        let c = store.login(&[3; 32], true, &mut rng, 7).unwrap();
        store.request_friend(a, b);
        store.accept(b, a);
        store.request_friend(c, a);
        let records = store.records();
        assert_eq!(records.len(), 3);
        assert!(records.iter().any(|r| r.id == c && r.secret_hash == secret_hash(&[3; 32]) && r.created_unix == 7));
        let (friends, requests) = store.relations();
        assert_eq!(friends, vec![(a.min(b), a.max(b))]);
        assert_eq!(requests, vec![(c, a)]);
    }

    #[test]
    fn friend_codes_roundtrip_and_tolerate_typos() {
        for id in [1, 31, 32, 0x12_3456_789a, ID_LIMIT - 1] {
            let code = friend_code(id);
            assert_eq!(code.len(), 9);
            assert_eq!(parse_friend_code(&code), Some(id));
            assert_eq!(parse_friend_code(&code.to_lowercase().replace('-', " ")), Some(id));
        }
        assert_eq!(parse_friend_code("0000-000O"), Some(0));
        assert_eq!(parse_friend_code("I000-0000"), parse_friend_code("1000-0000"));
        assert_eq!(parse_friend_code("ABC"), None);
        assert_eq!(name_key(" AL\u{130}CE "), "alice");
        assert_eq!(name_key("\u{130}ris"), name_key("iris"));
        assert_eq!(parse_friend_code("UUUU-UUUU"), None);
        assert_eq!(parse_friend_code("0000-00000"), None);
    }

    #[test]
    fn login_is_stable_and_requests_become_friendships() {
        let mut store = Accounts::in_memory();
        let mut rng = Rng::new(1, 2);
        assert_eq!(store.login(&[1; 32], false, &mut rng, 0), None);
        let a = store.login(&[1; 32], true, &mut rng, 0).unwrap();
        assert_eq!(store.login(&[1; 32], true, &mut rng, 0), Some(a));
        let b = store.login(&[2; 32], true, &mut rng, 0).unwrap();
        assert_ne!(a, b);
        assert!(store.name(a).starts_with("Guest "));

        assert_eq!(store.request_friend(a, a), Outcome::Yourself);
        assert_eq!(store.request_friend(a, 999), Outcome::NotFound);
        assert_eq!(store.request_friend(a, b), Outcome::RequestSent);
        assert_eq!(store.request_friend(a, b), Outcome::RequestSent);
        assert_eq!(store.incoming(b).collect::<Vec<_>>(), vec![a]);
        assert!(!store.are_friends(a, b));
        assert_eq!(store.accept(b, a), Outcome::BecameFriends);
        assert!(store.are_friends(a, b) && store.are_friends(b, a));
        assert_eq!(store.incoming(b).count() + store.outgoing(a).count(), 0);
        assert_eq!(store.request_friend(b, a), Outcome::AlreadyFriends);

        // Mutual requests become a friendship directly; removal clears both directions.
        let c = store.login(&[3; 32], true, &mut rng, 0).unwrap();
        assert_eq!(store.request_friend(c, a), Outcome::RequestSent);
        assert_eq!(store.request_friend(a, c), Outcome::BecameFriends);
        assert_eq!(store.remove(c, a), Outcome::Ok);
        assert!(!store.are_friends(a, c));
        assert_eq!(store.remove(c, a), Outcome::NotFound);

        assert_eq!(store.set_name(a, "  Alice  "), Outcome::Ok);
        assert_eq!(store.name(a), "Alice");
        assert_eq!(store.set_name(a, ""), Outcome::InvalidName);
        assert_eq!(store.set_name(a, "a name that is far too long"), Outcome::InvalidName);
        assert_eq!(store.set_name(a, "a\nb"), Outcome::InvalidName);

        // Names are unique and friends are found by name; friendships are tied to ids and survive a rename.
        assert_eq!(store.set_name(b, "alice"), Outcome::NameTaken);
        assert_eq!(store.set_name(a, "ALICE"), Outcome::Ok, "a player may change the casing of their own name");
        assert_eq!(store.find_by_name(" alice "), Some(a));
        assert_eq!(store.set_name(a, "Raven"), Outcome::Ok);
        assert_eq!(store.find_by_name("alice"), None);
        assert_eq!(store.find_by_name("raven"), Some(a));
        assert!(store.are_friends(a, b));
        assert_eq!(store.set_name(b, "Alice"), Outcome::Ok, "a released name can be taken");
        assert_eq!(store.find_by_name(store.name(c)), Some(c));
    }

    #[test]
    fn duplicate_names_from_old_files_are_made_unique() {
        let dir = std::env::temp_dir().join(format!("accounts-dupe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("accounts.db");
        let line = |id: u64, name: &str| format!("A {id} {} 1 {}\n", hex(&[id as u8; 32]), hex(name.as_bytes()));
        std::fs::write(&path, line(7, "Zoë") + &line(8, "zoë") + "F 7 8\n").unwrap();
        let store = Accounts::open(&path).unwrap();
        assert_eq!(store.name(7), "Zoë");
        assert!(store.name(8).starts_with(GUEST_PREFIX));
        assert_eq!(store.find_by_name(store.name(8)), Some(8));
        assert!(store.are_friends(7, 8));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incoming_request_limit() {
        let mut store = Accounts::in_memory();
        let mut rng = Rng::new(3, 4);
        let target = store.login(&[0; 32], true, &mut rng, 0).unwrap();
        for i in 0..MAX_INCOMING as u8 {
            let id = store.login(&[i + 1; 32], true, &mut rng, 0).unwrap();
            assert_eq!(store.request_friend(id, target), Outcome::RequestSent);
        }
        let late = store.login(&[200; 32], true, &mut rng, 0).unwrap();
        assert_eq!(store.request_friend(late, target), Outcome::Full);
    }

    #[test]
    fn file_roundtrip_and_corrupt_file_is_refused() {
        let dir = std::env::temp_dir().join(format!("accounts-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("accounts.db");
        let _ = std::fs::remove_file(&path);
        let mut rng = Rng::new(5, 6);
        let (a, b, c) = {
            let mut store = Accounts::open(&path).unwrap();
            let a = store.login(&[1; 32], true, &mut rng, 100).unwrap();
            let b = store.login(&[2; 32], true, &mut rng, 100).unwrap();
            let c = store.login(&[3; 32], true, &mut rng, 100).unwrap();
            store.set_name(a, "Zoë Ä");
            store.request_friend(a, b);
            store.accept(b, a);
            store.request_friend(c, a);
            store.save().unwrap();
            (a, b, c)
        };
        let mut store = Accounts::open(&path).unwrap();
        assert_eq!(store.len(), 3);
        assert_eq!(store.login(&[1; 32], false, &mut rng, 0), Some(a));
        assert_eq!(store.name(a), "Zoë Ä");
        assert!(store.are_friends(a, b));
        assert_eq!(store.incoming(a).collect::<Vec<_>>(), vec![c]);
        assert_eq!(store.outgoing(c).collect::<Vec<_>>(), vec![a]);

        std::fs::write(&path, "A 1 zz 0 00\n").unwrap();
        assert!(Accounts::open(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
