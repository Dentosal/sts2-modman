-- An invite now names the account it creates, so the admin decides usernames.
-- Invites issued before this carry no name and cannot be honoured; they are
-- dropped and must be issued again. One pending invite per username.
DROP TABLE invites;
CREATE TABLE invites (
    token_hash TEXT PRIMARY KEY,
    username   TEXT NOT NULL UNIQUE,
    expires_at INTEGER NOT NULL
);
