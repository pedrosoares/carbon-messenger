-- Forum channels (ticket #12): titled posts. A post's text is the first
-- message carrying its `post_id`, so it shares the full-text index and the
-- discussion can grow out of it.
CREATE TABLE forum_posts (
    id         TEXT PRIMARY KEY,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    author_id  TEXT NOT NULL REFERENCES users(id),
    title      TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX forum_posts_by_channel ON forum_posts(channel_id, created_at);

ALTER TABLE messages ADD COLUMN post_id TEXT REFERENCES forum_posts(id) ON DELETE CASCADE;

CREATE INDEX messages_by_post ON messages(post_id) WHERE post_id IS NOT NULL;
