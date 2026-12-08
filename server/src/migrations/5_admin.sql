-- Admins may view every user's clients on the web page. Granted and revoked
-- with the server's `admin` and `unadmin` commands.
ALTER TABLE users ADD COLUMN admin INTEGER NOT NULL DEFAULT 0;
