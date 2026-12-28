-- AutoMod message filters (ticket #13).
--
-- One row per filter rule of a server. `kind` selects what the rule does:
--   blocked_word  - block messages containing `pattern` (case-insensitive)
--   block_links   - block messages containing links
--   rate_limit    - at most `max_messages` posts per `window_secs` seconds
-- `enabled = 0` turns a rule off without deleting it. Members holding any
-- role listed in `automod_exempt_roles` are exempt from that rule.

CREATE TABLE automod_rules (
    id           TEXT PRIMARY KEY NOT NULL,
    server_id    TEXT NOT NULL REFERENCES servers (id) ON DELETE CASCADE,
    kind         TEXT NOT NULL,
    pattern      TEXT,
    enabled      INTEGER NOT NULL DEFAULT 1,
    max_messages INTEGER,
    window_secs  INTEGER,
    created_at   INTEGER NOT NULL
);

CREATE INDEX idx_automod_rules_server ON automod_rules (server_id);

CREATE TABLE automod_exempt_roles (
    rule_id TEXT NOT NULL REFERENCES automod_rules (id) ON DELETE CASCADE,
    role_id TEXT NOT NULL REFERENCES roles (id) ON DELETE CASCADE,
    PRIMARY KEY (rule_id, role_id)
);