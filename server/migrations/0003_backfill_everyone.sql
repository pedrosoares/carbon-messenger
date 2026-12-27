-- Backfill the managed `@everyone` role for servers that already existed
-- before `0002_roles.sql` added the `roles` table.
--
-- `0002_roles.sql` only creates the table; `create_server` inserts the
-- `@everyone` role for servers created from then on. A server row that was
-- already in `servers` when the table appeared would otherwise end up with
-- zero roles, so `permissions::role_context` would find no `@everyone` role
-- and refuse every member everything.
--
-- This is a separate migration rather than an edit to `0002_roles.sql`
-- because databases that already applied `0002_roles.sql` record its
-- checksum: changing that file would make the server refuse to start on
-- them. The `WHERE NOT EXISTS` guard keeps this idempotent, so servers that
-- do have an `@everyone` role are left alone.

INSERT INTO roles (id, server_id, name, position, permissions, managed, created_at)
SELECT
    -- A UUIDv4 built from SQLite's own randomness, in the same shape the
    -- application uses.
    lower(
        hex(randomblob(4)) || '-' ||
        hex(randomblob(2)) || '-4' || substr(hex(randomblob(2)), 2) || '-' ||
        substr('89ab', (abs(random()) % 4) + 1, 1) || substr(hex(randomblob(2)), 2) || '-' ||
        hex(randomblob(6))
    ),
    s.id,
    '@everyone',
    0,
    31, -- VIEW_CHANNEL | SEND_MESSAGES | READ_MESSAGE_HISTORY | CONNECT | REACT
    1,  -- managed: it applies to every member and cannot be deleted
    CAST(strftime('%s', 'now') AS INTEGER) * 1000
FROM servers s
WHERE NOT EXISTS (
    SELECT 1 FROM roles r WHERE r.server_id = s.id AND r.name = '@everyone'
);