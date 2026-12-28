-- Server verification levels (ticket #31).
--
-- A server owner picks a verification level that new members must meet before
-- they may post. `verification_level` selects the rule:
--   none         - anyone may post (the default)
--   account_age  - the account must be at least `verification_duration_secs`
--                  old before its owner may post
--   membership   - the member must have been in the server for at least
--                  `verification_duration_secs` before they may post
-- `verification_duration_secs` is ignored when the level is `none`. The server
-- owner and members who hold a role are exempt (see server/src/verification.rs).

ALTER TABLE servers ADD COLUMN verification_level TEXT NOT NULL DEFAULT 'none';
ALTER TABLE servers ADD COLUMN verification_duration_secs INTEGER NOT NULL DEFAULT 0;