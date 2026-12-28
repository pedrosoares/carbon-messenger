-- Direct messages (ticket #5).
--
-- A conversation is modelled so it can later hold more than two members
-- (group chats). `conversations` holds the conversation metadata;
-- `conversation_members` is the join table; `dm_messages` holds the messages.

CREATE TABLE conversations (
    id         TEXT PRIMARY KEY NOT NULL,
    kind       TEXT NOT NULL DEFAULT 'dm',
    created_at INTEGER NOT NULL
);

CREATE TABLE conversation_members (
    conversation_id TEXT NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    user_id         TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    joined_at       INTEGER NOT NULL,
    PRIMARY KEY (conversation_id, user_id)
);

CREATE INDEX idx_conversation_members_user ON conversation_members (user_id);

CREATE TABLE dm_messages (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    sender_id       TEXT NOT NULL REFERENCES users (id),
    content         TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE INDEX idx_dm_messages_conversation ON dm_messages (conversation_id, id);