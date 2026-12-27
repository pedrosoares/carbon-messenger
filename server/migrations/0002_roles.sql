-- Roles and role assignments (ticket #2).
--
-- `permissions` is a u64 bitset stored as a signed 64-bit integer (the bit
-- pattern round-trips exactly). Every server gets an `@everyone` role
-- (managed = 1) that applies to all members and cannot be deleted.

CREATE TABLE roles (
    id          TEXT PRIMARY KEY NOT NULL,
    server_id   TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    position    INTEGER NOT NULL DEFAULT 0,
    permissions INTEGER NOT NULL DEFAULT 0,
    managed     INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL
);

CREATE INDEX idx_roles_server ON roles (server_id, position);

CREATE TABLE member_roles (
    server_id TEXT NOT NULL,
    user_id   TEXT NOT NULL,
    role_id   TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
    PRIMARY KEY (server_id, user_id, role_id)
);

CREATE INDEX idx_member_roles_user ON member_roles (user_id);