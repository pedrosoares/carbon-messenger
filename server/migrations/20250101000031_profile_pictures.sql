-- Profile pictures and server icons (ticket #69).
-- The files live on the server disk in the attachment storage directory under
-- a generated name; these columns record that name and the detected type.
ALTER TABLE users ADD COLUMN avatar_stored_name TEXT;
ALTER TABLE users ADD COLUMN avatar_content_type TEXT;
ALTER TABLE servers ADD COLUMN icon_stored_name TEXT;
ALTER TABLE servers ADD COLUMN icon_content_type TEXT;
