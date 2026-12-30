-- Forum post titles are searchable (ticket #62). A post's text and its replies
-- are messages carrying the post's `post_id`, so `messages_fts` already finds
-- them; the title lives only in `forum_posts`, so it gets its own FTS index.
-- The `post_id` column is stored, not indexed, and the triggers keep the
-- index in step with inserts, title edits and deletes (cascades included).
CREATE VIRTUAL TABLE forum_post_titles_fts USING fts5(
    title,
    post_id UNINDEXED
);
INSERT INTO forum_post_titles_fts(title, post_id) SELECT title, id FROM forum_posts;

CREATE TRIGGER forum_post_titles_fts_ai AFTER INSERT ON forum_posts BEGIN
    INSERT INTO forum_post_titles_fts(title, post_id) VALUES (new.title, new.id);
END;
CREATE TRIGGER forum_post_titles_fts_ad AFTER DELETE ON forum_posts BEGIN
    DELETE FROM forum_post_titles_fts WHERE post_id = old.id;
END;
CREATE TRIGGER forum_post_titles_fts_au AFTER UPDATE OF title ON forum_posts BEGIN
    DELETE FROM forum_post_titles_fts WHERE post_id = old.id;
    INSERT INTO forum_post_titles_fts(title, post_id) VALUES (new.title, new.id);
END;
