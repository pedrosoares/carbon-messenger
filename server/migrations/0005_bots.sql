-- Bots (ticket #15).
--
-- A bot is an ordinary user row with `is_bot = 1`: it is a member of servers,
-- holds the permissions of its roles and posts messages like anyone. The
-- `bots` table links the bot to its owner and holds the bot token, which is
-- the only credential a bot ever uses (HTTP bearer token and WebSocket
-- `?token=`). Resetting the token replaces it here, which invalidates the old
-- one everywhere at once.

ALTER TABLE users ADD COLUMN is_bot INTEGER NOT NULL DEFAULT 0;

CREATE TABLE bots (
    id         TEXT PRIMARY KEY NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    owner_id   TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token      TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_bots_owner ON bots (owner_id);