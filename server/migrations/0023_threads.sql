-- Threads (ticket #20): conversations started from a message.
--
-- A thread belongs to the channel of its parent message, so access to a
-- thread follows access to that channel: whoever cannot view the parent
-- channel cannot read or post in the thread (enforced server-side).
CREATE TABLE threads (
    id                TEXT PRIMARY KEY,
    channel_id        TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    parent_message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    title             TEXT NOT NULL,
    created_by        TEXT NOT NULL REFERENCES users(id),
    created_at        INTEGER NOT NULL
);

CREATE INDEX threads_by_channel ON threads(channel_id, created_at);

-- Messages posted in a thread carry its id; channel messages leave it NULL.
ALTER TABLE messages ADD COLUMN thread_id TEXT REFERENCES threads(id) ON DELETE CASCADE;

CREATE INDEX messages_by_thread ON messages(thread_id) WHERE thread_id IS NOT NULL;