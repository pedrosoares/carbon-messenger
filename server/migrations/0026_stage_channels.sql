-- Stage channels (ticket #11).
--
-- A stage channel is a larger-talk format: only invited speakers publish
-- audio, the audience listens. The server is the source of truth for who may
-- speak: a voice token for a stage channel only grants publishing to members
-- listed in stage_speakers, so the media server (not just the UI) stops
-- audience members from publishing audio.
--
-- One row per stage channel holds the current topic and whether the stage is
-- started. Speakers and raised hands are rows in the two child tables.
CREATE TABLE stage_channels (
    channel_id TEXT PRIMARY KEY REFERENCES channels(id) ON DELETE CASCADE,
    topic      TEXT,
    started    INTEGER NOT NULL DEFAULT 0,
    started_by TEXT REFERENCES users(id),
    started_at INTEGER
);

-- Members currently on stage, in invite order.
CREATE TABLE stage_speakers (
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    invited_at INTEGER NOT NULL,
    PRIMARY KEY (channel_id, user_id)
);

-- Audience members with a raised hand, oldest first.
CREATE TABLE stage_hands (
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    raised_at  INTEGER NOT NULL,
    PRIMARY KEY (channel_id, user_id)
);