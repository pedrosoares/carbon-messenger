-- Full-text search index (ticket #6).
--
-- FTS5 external-content tables mirror the `messages` and `dm_messages`
-- tables; the triggers below keep them in sync on insert, update and delete,
-- so the index is always correct without any application-side bookkeeping.

CREATE VIRTUAL TABLE messages_fts USING fts5(
    content,
    content='messages',
    content_rowid='id'
);
INSERT INTO messages_fts(rowid, content) SELECT id, content FROM messages;

CREATE TRIGGER messages_fts_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
END;
CREATE TRIGGER messages_fts_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content)
    VALUES ('delete', old.id, old.content);
END;
CREATE TRIGGER messages_fts_au AFTER UPDATE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, content)
    VALUES ('delete', old.id, old.content);
    INSERT INTO messages_fts(rowid, content) VALUES (new.id, new.content);
END;

CREATE VIRTUAL TABLE dm_messages_fts USING fts5(
    content,
    content='dm_messages',
    content_rowid='id'
);
INSERT INTO dm_messages_fts(rowid, content) SELECT id, content FROM dm_messages;

CREATE TRIGGER dm_messages_fts_ai AFTER INSERT ON dm_messages BEGIN
    INSERT INTO dm_messages_fts(rowid, content) VALUES (new.id, new.content);
END;
CREATE TRIGGER dm_messages_fts_ad AFTER DELETE ON dm_messages BEGIN
    INSERT INTO dm_messages_fts(dm_messages_fts, rowid, content)
    VALUES ('delete', old.id, old.content);
END;
CREATE TRIGGER dm_messages_fts_au AFTER UPDATE ON dm_messages BEGIN
    INSERT INTO dm_messages_fts(dm_messages_fts, rowid, content)
    VALUES ('delete', old.id, old.content);
    INSERT INTO dm_messages_fts(rowid, content) VALUES (new.id, new.content);
END;