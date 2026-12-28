-- Incoming webhooks (ticket #16): a channel-scoped secret address that lets
-- an external service post into a channel without an account. The token is
-- the secret half of the address; revoking sets revoked_at, after which the
-- address refuses posts.
CREATE TABLE webhooks (
    id         TEXT PRIMARY KEY NOT NULL,
    channel_id TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    token      TEXT NOT NULL UNIQUE,
    created_by TEXT NOT NULL REFERENCES users (id),
    created_at INTEGER NOT NULL,
    revoked_at INTEGER
);

CREATE INDEX idx_webhooks_channel ON webhooks (channel_id);

-- Webhook messages record the webhook that posted them and the display name
-- they were posted with (defaulting to the webhook's name). Both are NULL
-- for ordinary messages.
ALTER TABLE messages ADD COLUMN webhook_id TEXT REFERENCES webhooks (id);
ALTER TABLE messages ADD COLUMN webhook_name TEXT;