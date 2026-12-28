-- Audit log of moderation actions (ticket #24).
--
-- One row per action, never updated. `action` is the snake_case name of a
-- `ModerationAction`; `id` grows with every entry, which is what the list is
-- ordered and paged by.

CREATE TABLE audit_log (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    server_id  TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    action     TEXT NOT NULL,
    actor_id   TEXT NOT NULL,
    target_id  TEXT NOT NULL,
    reason     TEXT,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_audit_log_server ON audit_log (server_id, id);
