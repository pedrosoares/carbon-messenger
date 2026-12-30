-- Forum tags (ticket #60): a forum channel's managers define tags, members put
-- them on posts. Deleting a tag removes it from every post; the posts stay.
CREATE TABLE forum_tags (
    id         TEXT PRIMARY KEY NOT NULL,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    UNIQUE (channel_id, name)
);

CREATE TABLE forum_post_tags (
    post_id TEXT NOT NULL REFERENCES forum_posts(id) ON DELETE CASCADE,
    tag_id  TEXT NOT NULL REFERENCES forum_tags(id) ON DELETE CASCADE,
    PRIMARY KEY (post_id, tag_id)
);

CREATE INDEX forum_post_tags_by_tag ON forum_post_tags(tag_id);
