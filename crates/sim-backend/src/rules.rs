//! Database-independent game rules: match placement, rating (Elo), experience and level,
//! username and password rules. All are pure functions covered by unit tests.

/// Guest account IDs are below this number (the lobby's 40-bit IDs).
pub const GUEST_ID_LIMIT: u64 = 1 << 40;
/// Upper bound for password account IDs, so they stay exact integers in JavaScript (2^53).
pub const USER_ID_LIMIT: u64 = 1 << 53;
pub const START_RATING: i32 = 1000;
const ELO_K: f64 = 32.0;
pub const MIN_PASSWORD: usize = 10;
pub const MAX_PASSWORD: usize = 128;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Win,
    Loss,
    Draw,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Win => "win",
            Outcome::Loss => "loss",
            Outcome::Draw => "draw",
        }
    }
}

/// A player's placement in a match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub user_id: u64,
    pub slot: u8,
    pub score: i64,
    /// 1 = first; equal scores share a placement.
    pub placement: u16,
    pub outcome: Outcome,
}

/// Places the server-reported `(player, score)` list (in slot order). A sole top score wins;
/// players sharing the top score draw; everyone else loses. In a single-player match, or when
/// everyone is tied, everyone draws.
pub fn place(players: &[(u64, i64)]) -> Vec<Placed> {
    let best = players.iter().map(|p| p.1).max().unwrap_or(0);
    let at_best = players.iter().filter(|p| p.1 == best).count();
    players
        .iter()
        .enumerate()
        .map(|(slot, &(user_id, score))| {
            let placement = 1 + players.iter().filter(|p| p.1 > score).count() as u16;
            let outcome = if players.len() < 2 || at_best == players.len() {
                Outcome::Draw
            } else if score < best {
                Outcome::Loss
            } else if at_best == 1 {
                Outcome::Win
            } else {
                Outcome::Draw
            };
            Placed { user_id, slot: slot as u8, score, placement, outcome }
        })
        .collect()
}

/// Multiplayer Elo: each player is treated as having played a separate game against every
/// other player (higher score wins), and the change is divided by the number of opponents.
/// Ratings do not change in a single-player match.
pub fn rating_changes(scores: &[i64], ratings: &[i32]) -> Vec<i32> {
    let n = scores.len();
    if n < 2 {
        return vec![0; n];
    }
    (0..n)
        .map(|i| {
            let mut sum = 0.0;
            for j in (0..n).filter(|&j| j != i) {
                let expected = 1.0 / (1.0 + 10f64.powf(f64::from(ratings[j] - ratings[i]) / 400.0));
                let actual = match scores[i].cmp(&scores[j]) {
                    std::cmp::Ordering::Greater => 1.0,
                    std::cmp::Ordering::Equal => 0.5,
                    std::cmp::Ordering::Less => 0.0,
                };
                sum += actual - expected;
            }
            (ELO_K * sum / (n - 1) as f64).round() as i32
        })
        .collect()
}

/// Experience gained per match.
pub fn xp_for(outcome: Outcome, players: usize) -> i32 {
    if players < 2 {
        return 10;
    }
    match outcome {
        Outcome::Win => 100,
        Outcome::Draw => 60,
        Outcome::Loss => 40,
    }
}

/// Total experience needed to reach `level`: 50·L·(L−1) (2: 100, 3: 300, 4: 600…).
pub fn xp_for_level(level: i32) -> i64 {
    let l = i64::from(level.max(1));
    50 * l * (l - 1)
}

/// The level corresponding to a total amount of experience.
pub fn level_for(xp: i64) -> i32 {
    let mut level = 1;
    while level < 1000 && xp >= xp_for_level(level + 1) {
        level += 1;
    }
    level
}

/// Username: 3–20 characters; letters, digits and underscores.
pub fn valid_username(name: &str) -> bool {
    (3..=20).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Password: 10–128 characters, must not contain the username.
pub fn password_problem(username: &str, password: &str) -> Option<&'static str> {
    let len = password.chars().count();
    if len < MIN_PASSWORD {
        return Some("password_too_short");
    }
    if len > MAX_PASSWORD {
        return Some("password_too_long");
    }
    if password.to_lowercase().contains(&username.to_lowercase()) {
        return Some("password_contains_username");
    }
    None
}

/// Leaderboard names: `<game>:rating` and `<game>:wins`.
pub fn valid_board(board: &str) -> bool {
    let Some((game, kind)) = board.split_once(':') else { return false };
    !game.is_empty()
        && game.len() <= 32
        && game.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && matches!(kind, "rating" | "wins" | "level")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_and_outcomes() {
        let p = place(&[(1, 5), (2, 9), (3, 5)]);
        assert_eq!(p.iter().map(|p| p.placement).collect::<Vec<_>>(), [2, 1, 2]);
        assert_eq!(p.iter().map(|p| p.outcome).collect::<Vec<_>>(), [Outcome::Loss, Outcome::Win, Outcome::Loss]);
        let tie = place(&[(1, 9), (2, 9), (3, 1)]);
        assert_eq!(tie.iter().map(|p| p.outcome).collect::<Vec<_>>(), [Outcome::Draw, Outcome::Draw, Outcome::Loss]);
        assert!(place(&[(1, 3), (2, 3)]).iter().all(|p| p.outcome == Outcome::Draw));
        assert_eq!(place(&[(1, 3)])[0].outcome, Outcome::Draw);
        assert_eq!(place(&[(7, -1), (8, -4)])[0].outcome, Outcome::Win);
    }

    #[test]
    fn elo_is_zero_sum_and_favours_the_underdog() {
        let even = rating_changes(&[10, 0], &[1000, 1000]);
        assert_eq!(even, [16, -16]);
        let upset = rating_changes(&[10, 0], &[800, 1200]);
        assert!(upset[0] > 16 && upset[0] == -upset[1]);
        let four = rating_changes(&[4, 3, 2, 1], &[1000; 4]);
        assert_eq!(four.iter().sum::<i32>(), 0);
        assert!(four[0] > four[1] && four[2] > four[3]);
        assert_eq!(rating_changes(&[5], &[1000]), [0]);
        assert_eq!(rating_changes(&[1, 1], &[1000, 1000]), [0, 0]);
    }

    #[test]
    fn levels_follow_the_xp_curve() {
        assert_eq!(level_for(0), 1);
        assert_eq!(level_for(99), 1);
        assert_eq!(level_for(100), 2);
        assert_eq!(level_for(299), 2);
        assert_eq!(level_for(300), 3);
        assert_eq!(level_for(xp_for_level(40)), 40);
    }

    #[test]
    fn names_passwords_and_boards() {
        assert!(valid_username("Alice_01"));
        assert!(!valid_username("ab") && !valid_username("josé") && !valid_username("a b c"));
        assert_eq!(password_problem("alice", "short"), Some("password_too_short"));
        assert_eq!(password_problem("alice", "xxALICExx1234"), Some("password_contains_username"));
        assert_eq!(password_problem("alice", "correct horse battery staple"), None);
        assert!(valid_board("mygame:rating") && valid_board("other_game:wins"));
        assert!(!valid_board("mygame") && !valid_board("MyGame:rating") && !valid_board("a:x"));
    }
}
