-- Replies (ticket #3).
--
-- A message may quote another message in the same channel. `reply_to` holds
-- the parent message id.
--
-- There is deliberately no foreign key here. When the parent is deleted the
-- id must stay, so the reply can still render its quote as "original message
-- unavailable" instead of silently losing it. (An `ON DELETE SET NULL` would
-- null the column and the reply would look like an ordinary message; SQLite
-- also enforces foreign keys by default through sqlx, so a plain reference
-- would make deleting the parent fail outright.) The server validates that a
-- reply's parent exists in the same channel when the reply is posted.

ALTER TABLE messages ADD COLUMN reply_to INTEGER;

CREATE INDEX idx_messages_reply_to ON messages (reply_to);
