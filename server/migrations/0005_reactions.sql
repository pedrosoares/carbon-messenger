-- Emoji reactions (ticket #4).
--
-- One row per (message, user, emoji): a user can react to a message with a
-- given emoji at most once, and the count shown in the UI is simply the
-- number of rows for that (message, emoji).

CREATE TABLE message_reactions (
    message_id INTEGER NOT NULL,
    user_id    TEXT NOT NULL,
    emoji      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (message_id, user_id, emoji)
);

CREATE INDEX idx_message_reactions_message ON message_reactions (message_id);