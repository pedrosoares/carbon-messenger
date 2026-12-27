-- Per-channel role permission overrides (ticket #19).
--
-- A row says how one role's channel-level permissions are set on one channel.
-- `allow` and `deny` are bitsets over the channel-level permission bits (see
-- `CHANNEL_PERMISSION_BITS` in the protocol crate); a bit set in both is
-- denied, a bit set in neither means "inherit", i.e. the role's server-wide
-- permission decides.
--
-- Only bits that are actually overridden get a row, so an all-inherit channel
-- stores nothing and behaves exactly as before this table existed.
--
-- Renumbered from 0006 to 0009 because 0006_bots.sql also claimed version 6
-- (ticket #14) and 0008 is taken by ticket #5's DMs migration. The statements
-- are idempotent so a database that already ran this file as 0006 can run it
-- again as 0009 without failing.

CREATE TABLE IF NOT EXISTS channel_role_overrides (
    channel_id TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
    role_id    TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
    allow      INTEGER NOT NULL DEFAULT 0,
    deny       INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, role_id)
);

CREATE INDEX IF NOT EXISTS idx_channel_role_overrides_role ON channel_role_overrides (role_id);