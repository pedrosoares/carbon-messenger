-- File attachments (ticket #21). Files are stored self-hosted on the server's
-- disk; this table records the metadata and the on-disk path. A file is only
-- served to members who can view the message it is attached to, so the
-- message link is what authorizes a download.

CREATE TABLE attachments (
    id           TEXT PRIMARY KEY NOT NULL,
    message_id   INTEGER REFERENCES messages (id) ON DELETE SET NULL,
    channel_id   TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    uploader_id  TEXT NOT NULL REFERENCES users (id),
    filename     TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size         INTEGER NOT NULL,
    stored_name  TEXT NOT NULL,
    created_at   INTEGER NOT NULL
);

-- Attachments are listed per message, and a message's attachments are removed
-- with it.
CREATE INDEX idx_attachments_message ON attachments (message_id);
-- Unattached uploads (uploaded but never sent) are cleaned up per channel.
CREATE INDEX idx_attachments_channel ON attachments (channel_id);