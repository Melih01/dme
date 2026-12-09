-- DME backend: initial schema.
--
-- Nothing is written to the database during a match. The simulation and inputs are processed in
-- the game server's memory; when a match ends, the server sends the signed result to the backend,
-- which updates these tables in a single transaction.

-- Player accounts. ID ranges:
--   1 .. 2^40-1  the lobby's guest accounts (secret key on the device); added here on their
--                first match or when a password is linked.
--   2^40 ..      accounts created directly with a username + password.
CREATE TABLE users (
    id              BIGINT PRIMARY KEY CHECK (id > 0),
    username        TEXT,
    -- Argon2id in PHC format ($argon2id$v=19$m=...,t=...,p=...$salt$hash). NULL: guest.
    password_hash   TEXT,
    email           TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_login_at   TIMESTAMPTZ,
    CHECK (username IS NULL OR username ~ '^[A-Za-z0-9_]{3,20}$'),
    CHECK ((username IS NULL) = (password_hash IS NULL))
);
CREATE UNIQUE INDEX users_username_lower ON users (lower(username)) WHERE username IS NOT NULL;
CREATE UNIQUE INDEX users_email_lower ON users (lower(email)) WHERE email IS NOT NULL;

-- Display name, level and experience.
CREATE TABLE player_profiles (
    user_id         BIGINT PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    display_name    TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 20),
    -- The name's comparison form (trimmed, lowercase). Computed in Rust with the same rule as
    -- the lobby (`sim_platform::accounts::name_key`): independent of the database's locale, so
    -- e.g. "ZOË" and "zoë" are the same name on every server.
    name_key        TEXT NOT NULL,
    level           INTEGER NOT NULL DEFAULT 1 CHECK (level >= 1),
    xp              BIGINT NOT NULL DEFAULT 0 CHECK (xp >= 0),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- Players add friends by this name; names can change, relations are stored by ID.
CREATE UNIQUE INDEX player_profiles_name ON player_profiles (name_key);

-- Sessions. The token itself is not stored, only its BLAKE3 hash: even if the database leaks,
-- sessions cannot be hijacked.
CREATE TABLE sessions (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash      BYTEA NOT NULL UNIQUE CHECK (octet_length(token_hash) = 32),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ NOT NULL,
    last_seen_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    revoked_at      TIMESTAMPTZ,
    ip              TEXT,
    user_agent      TEXT
);
CREATE INDEX sessions_user ON sessions (user_id);
CREATE INDEX sessions_expires ON sessions (expires_at);

-- Items owned by the player.
CREATE TABLE inventory (
    user_id         BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    item_id         TEXT NOT NULL CHECK (item_id ~ '^[a-z0-9_.-]{1,64}$'),
    quantity        INTEGER NOT NULL CHECK (quantity >= 0),
    acquired_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, item_id)
);

-- Per-game wins, losses and other stats.
CREATE TABLE player_stats (
    user_id         BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    game            TEXT NOT NULL,
    matches         INTEGER NOT NULL DEFAULT 0,
    wins            INTEGER NOT NULL DEFAULT 0,
    losses          INTEGER NOT NULL DEFAULT 0,
    draws           INTEGER NOT NULL DEFAULT 0,
    total_score     BIGINT NOT NULL DEFAULT 0,
    best_score      BIGINT,
    rating          INTEGER NOT NULL DEFAULT 1000,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, game)
);

-- Match history. The signature prevents the same result from being processed twice (even if the server resends it).
CREATE TABLE match_history (
    id              BIGSERIAL PRIMARY KEY,
    server          TEXT NOT NULL,
    game            TEXT NOT NULL,
    server_match_id BIGINT NOT NULL,
    tick            INTEGER NOT NULL,
    final_hash      TEXT NOT NULL,
    signature       TEXT NOT NULL UNIQUE,
    player_count    SMALLINT NOT NULL,
    finished_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX match_history_finished ON match_history (finished_at DESC);

-- Each player's result in a match (part of the match history).
CREATE TABLE match_players (
    match_id        BIGINT NOT NULL REFERENCES match_history (id) ON DELETE CASCADE,
    user_id         BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    slot            SMALLINT NOT NULL,
    score           BIGINT NOT NULL,
    placement       SMALLINT NOT NULL,
    outcome         TEXT NOT NULL CHECK (outcome IN ('win', 'loss', 'draw')),
    rating_before   INTEGER NOT NULL,
    rating_after    INTEGER NOT NULL,
    xp_gained       INTEGER NOT NULL,
    PRIMARY KEY (match_id, user_id)
);
CREATE INDEX match_players_user ON match_players (user_id, match_id DESC);

-- Friendships: (requester, addressee); status = 'accepted' once accepted. There is a single
-- row per pair (both directions refer to the same row).
CREATE TABLE friendships (
    requester_id    BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    addressee_id    BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    status          TEXT NOT NULL CHECK (status IN ('pending', 'accepted')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    accepted_at     TIMESTAMPTZ,
    PRIMARY KEY (requester_id, addressee_id),
    CHECK (requester_id <> addressee_id)
);
CREATE UNIQUE INDEX friendships_pair ON friendships (LEAST(requester_id, addressee_id), GREATEST(requester_id, addressee_id));
CREATE INDEX friendships_addressee ON friendships (addressee_id);

-- Leaderboards: board names like 'mygame:rating', 'mygame:wins'.
CREATE TABLE leaderboards (
    board           TEXT NOT NULL,
    user_id         BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    score           BIGINT NOT NULL,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (board, user_id)
);
CREATE INDEX leaderboards_rank ON leaderboards (board, score DESC, user_id);

-- Bans and sanctions. expires_at NULL: indefinite. revoked_at set: lifted.
CREATE TABLE sanctions (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN ('ban', 'mute', 'matchmaking')),
    reason          TEXT NOT NULL,
    issued_by       TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ,
    revoked_at      TIMESTAMPTZ
);
CREATE INDEX sanctions_user ON sanctions (user_id);

-- Purchases and item movements. provider_ref is the payment provider's transaction ID; the same
-- payment is never processed twice.
CREATE TABLE transactions (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind            TEXT NOT NULL CHECK (kind IN ('purchase', 'grant', 'refund', 'reward')),
    item_id         TEXT NOT NULL,
    quantity        INTEGER NOT NULL,
    amount_cents    BIGINT NOT NULL DEFAULT 0,
    currency        CHAR(3),
    provider        TEXT,
    provider_ref    TEXT,
    status          TEXT NOT NULL CHECK (status IN ('pending', 'completed', 'failed', 'refunded')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX transactions_provider_ref ON transactions (provider, provider_ref) WHERE provider_ref IS NOT NULL;
CREATE INDEX transactions_user ON transactions (user_id, created_at DESC);
