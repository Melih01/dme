-- The lobby's guest accounts now live here (previously `/var/lib/dme/<game>-accounts.db`).
--
-- A guest account is tied to a 32-byte secret stored on the client's device; only the secret's
-- hash (`sim_platform::accounts::secret_hash`, a BLAKE3 derivation) is stored here. A guest
-- account with a linked password is the same row: the hash stays and the game keeps logging in
-- from the device.
ALTER TABLE users ADD COLUMN guest_secret_hash BYTEA CHECK (octet_length(guest_secret_hash) = 32);
CREATE UNIQUE INDEX users_guest_secret ON users (guest_secret_hash) WHERE guest_secret_hash IS NOT NULL;

-- For the sanction list (the lobby polls it every 15 seconds) and login checks.
CREATE INDEX sanctions_active ON sanctions (kind, user_id) WHERE revoked_at IS NULL;
