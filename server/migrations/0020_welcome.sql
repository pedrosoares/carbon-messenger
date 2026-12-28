-- Server welcome screen (ticket #34): a short description and a few suggested
-- channels, shown to new members until they dismiss it.
CREATE TABLE welcome_screens (
    server_id   TEXT PRIMARY KEY NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    enabled     INTEGER NOT NULL DEFAULT 0,
    description TEXT NOT NULL DEFAULT ''
);

CREATE TABLE welcome_channels (
    server_id  TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    line       TEXT NOT NULL,
    position   INTEGER NOT NULL,
    PRIMARY KEY (server_id, channel_id)
);

-- Members who joined while the screen was enabled and have not dismissed it.
CREATE TABLE welcome_pending (
    server_id TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    user_id   TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    PRIMARY KEY (server_id, user_id)
);
