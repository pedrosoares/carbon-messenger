-- Announcement channels (ticket #33).
--
-- An announcement channel is an ordinary channel of kind 'announcement': only
-- roles holding the Post Announcements permission post into it, everyone with
-- access reads it. A manager of another server may follow it, and new
-- announcements are copied into a channel of their choosing, marked with the
-- source they came from.

-- The source of a copied announcement, stored denormalized on the copy: the
-- columns are plain text with no foreign keys, so a copy survives the source
-- channel or server being deleted and still shows where it came from.
ALTER TABLE messages ADD COLUMN forwarded_server_id TEXT;
ALTER TABLE messages ADD COLUMN forwarded_server_name TEXT;
ALTER TABLE messages ADD COLUMN forwarded_channel_id TEXT;
ALTER TABLE messages ADD COLUMN forwarded_channel_name TEXT;

-- Follows of announcement channels. One row means: new messages posted into
-- `source_channel_id` are copied into `target_channel_id` of `target_server_id`.
-- The pair (source, target) is the primary key: a channel receives at most one
-- copy of each announcement, no matter how many managers set the follow up.
-- Deleting the source channel removes its follows; deleting a target channel
-- or server removes the follows that point at it.
CREATE TABLE announcement_follows (
    source_channel_id TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    target_server_id  TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    target_channel_id TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    followed_by       TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at        INTEGER NOT NULL,
    PRIMARY KEY (source_channel_id, target_channel_id)
);

-- The copy path: every follow whose target is one channel, so deleting a
-- channel or listing a channel's follows stays cheap.
CREATE INDEX idx_announcement_follows_target ON announcement_follows (target_channel_id);