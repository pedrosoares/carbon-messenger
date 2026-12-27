-- Member timeouts (ticket #7).
--
-- One row per (server, member): while `expires_at` is in the future the
-- member can read but cannot post, react or speak in that server. The server
-- enforces this on every write; the row is deleted when the timeout is
-- removed early, or simply left to expire.

CREATE TABLE member_timeouts (
    server_id  TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    user_id    TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    actor_id   TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (server_id, user_id)
);

CREATE INDEX idx_member_timeouts_expires ON member_timeouts (expires_at);