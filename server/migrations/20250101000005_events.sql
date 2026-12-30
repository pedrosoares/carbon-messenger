-- Scheduled events (ticket #14).
--
-- An event belongs to a server and points either at one of its channels or at
-- a free-text place. `starts_at` is Unix milliseconds, like every other
-- timestamp in the schema, so each client can render it in its own time zone.
--
-- `notified` marks that the start notice has already been pushed, so a server
-- restart does not announce the same event twice.

CREATE TABLE events (
    id          TEXT PRIMARY KEY NOT NULL,
    server_id   TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    starts_at   INTEGER NOT NULL,
    channel_id  TEXT,
    place       TEXT,
    created_by  TEXT NOT NULL REFERENCES users (id),
    created_at  INTEGER NOT NULL,
    notified    INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_events_server_start ON events (server_id, starts_at);

-- "I'm interested": one row per member who marked interest in an event.
CREATE TABLE event_interests (
    event_id TEXT NOT NULL REFERENCES events (id) ON DELETE CASCADE,
    user_id  TEXT NOT NULL REFERENCES users (id),
    PRIMARY KEY (event_id, user_id)
);