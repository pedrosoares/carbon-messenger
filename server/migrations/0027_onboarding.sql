-- Member onboarding (ticket #32).
--
-- The server owner sets up questions whose options each grant a role. A new
-- member answers them on joining and receives the chosen roles; channels
-- unlocked by those roles appear immediately through the usual
-- `MemberRolesUpdated` fan-out.
--
-- Only roles without management or moderation permissions may be granted;
-- that rule is enforced in code (permissions::is_privileged), not here.

CREATE TABLE onboarding_questions (
    id         TEXT PRIMARY KEY NOT NULL,
    server_id  TEXT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    prompt     TEXT NOT NULL,
    position   INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE onboarding_options (
    id          TEXT PRIMARY KEY NOT NULL,
    question_id TEXT NOT NULL REFERENCES onboarding_questions(id) ON DELETE CASCADE,
    label       TEXT NOT NULL,
    -- Deleting the role removes the option: a question may not grant a role
    -- that no longer exists.
    role_id     TEXT NOT NULL REFERENCES roles(id) ON DELETE CASCADE
);

-- Which members have already been through the onboarding of a server.
CREATE TABLE onboarding_completions (
    server_id    TEXT NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    user_id      TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    completed_at INTEGER NOT NULL,
    PRIMARY KEY (server_id, user_id)
);