-- Emoji reactions (ticket #4).
--
-- One row per (message, user, emoji): a user can react to a message with a
-- given emoji at most once, and the count shown in the UI is simply the
-- number of rows for that (message, emoji).
--
-- Renumbered from 0005 to 0007: 0005_bots.sql originally also claimed
-- version 5, and the file is now 0006_bots.sql (ticket #14). An existing
-- database may have recorded this file as version 5, so it would run again as
-- 0007; the statements are idempotent to make that safe. If a database
-- recorded this file (not the bots one) as version 5, sqlx would refuse the
-- changed migration at version 5; the manual fix is
--   DELETE FROM _sqlx_migrations WHERE version = 5;
-- which lets 0006_bots run fresh and this file run again as 0007 (a no-op).

CREATE TABLE IF NOT EXISTS message_reactions (
    message_id INTEGER NOT NULL,
    user_id    TEXT NOT NULL,
    emoji      TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (message_id, user_id, emoji)
);

CREATE INDEX IF NOT EXISTS idx_message_reactions_message ON message_reactions (message_id);
