-- Replies (ticket #3).
--
-- A message may quote another message in the same channel. `reply_to` points
-- at the parent; if the parent is ever removed the column goes NULL and the
-- reply renders as "original message unavailable".

ALTER TABLE messages ADD COLUMN reply_to INTEGER REFERENCES messages (id) ON DELETE SET NULL;

CREATE INDEX idx_messages_reply_to ON messages (reply_to);