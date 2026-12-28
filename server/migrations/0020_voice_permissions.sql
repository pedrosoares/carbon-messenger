-- Voice channels (ticket #8).
--
-- Drop-in voice channels need the CONNECT and SPEAK bits. New servers get
-- them through `Permissions::DEFAULT` when `create_server` inserts the
-- `@everyone` role, but servers created before this ticket have an
-- `@everyone` role without them, so no member could join voice there.
--
-- This migration ORs the two bits into every managed `@everyone` role. It
-- only adds bits, so permissions an operator granted or removed on top stay
-- as they are; the statement is idempotent.

UPDATE roles
SET permissions = permissions | 3072 -- CONNECT (1 << 10) | SPEAK (1 << 11)
WHERE name = '@everyone' AND managed = 1;