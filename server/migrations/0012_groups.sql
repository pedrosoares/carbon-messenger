-- Group chats (ticket #22).
--
-- `conversations` already models any number of members through
-- `conversation_members`; groups only need a display name. DMs keep
-- `kind = 'dm'` and no name; groups use `kind = 'group'`.

ALTER TABLE conversations ADD COLUMN name TEXT;