-- Slash commands (ticket #35). A bot registers its commands through the
-- developer API; they are offered in every channel where both the user and the
-- bot may post. `options` holds the option definitions as JSON.

CREATE TABLE bot_commands (
    bot_id      TEXT NOT NULL REFERENCES bots (id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    description TEXT NOT NULL,
    options     TEXT NOT NULL,
    PRIMARY KEY (bot_id, name)
);
