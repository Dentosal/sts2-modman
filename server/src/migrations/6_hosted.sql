-- Mod files are stored on the server; clients no longer exchange them with
-- each other, so nothing about how to reach a client is kept.
ALTER TABLE clients DROP COLUMN public_ip;
ALTER TABLE clients DROP COLUMN local_ip;
ALTER TABLE clients DROP COLUMN port;
-- What was a client's public key is now only a random name it knows itself by.
ALTER TABLE clients RENAME COLUMN public_key TO key;

-- The server holds none of the zips published so far: each mod is unpublished
-- until its host uploads it.
UPDATE mods SET version = NULL, sha256 = NULL, size = NULL;
