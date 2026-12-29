-- Activities (ticket #17): web apps (games/tools) that members run together
-- inside a channel. An Activity is a URL loaded in a sandboxed webview; the
-- server relays messages between its participants but never exposes the user's
-- token, local files or other channels to the web app.
--
-- `created_by` is nullable: the built-in example activity is seeded here and
-- has no author. Activities registered by a member reference that member.
CREATE TABLE activities (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    url         TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    created_by  TEXT REFERENCES users (id) ON DELETE SET NULL,
    created_at  INTEGER NOT NULL
);

-- The built-in example activity: a shared drawing game served by this server
-- at /activities/example. Its URL is a path the client resolves against the
-- server's base URL, so it works regardless of the host or port.
INSERT INTO activities (id, name, url, description, created_by, created_at)
VALUES (
    '00000000-0000-4000-8000-000000000017',
    'Shared Canvas',
    '/activities/example',
    'A simple shared drawing game: draw together with everyone in the Activity.',
    NULL,
    CAST(strftime('%s', 'now') AS INTEGER) * 1000
);