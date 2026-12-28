-- Member bans (ticket #23).
--
-- One row per (server, user): while a row exists the user is banned from the
-- server. Banning removes the membership at once; the ban blocks rejoining by
-- any invite until a moderator lifts it.

CREATE TABLE server_bans (
    server_id  TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    user_id    TEXT NOT NULL,
    actor_id   TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (server_id, user_id)
);