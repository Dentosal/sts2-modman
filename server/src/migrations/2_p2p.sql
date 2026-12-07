-- Mod files now move peer-to-peer between clients; the server only coordinates.

-- A running copy of the client. A user can have several.
CREATE TABLE clients (
    id         INTEGER PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    public_key TEXT NOT NULL UNIQUE,  -- hex X25519 key peers authenticate and encrypt to
    name       TEXT NOT NULL,         -- computer name, for display
    public_ip  TEXT NOT NULL,         -- as observed by the server
    local_ip   TEXT,                  -- LAN address reported by the client
    port       INTEGER NOT NULL,      -- TCP port the client accepts peers on
    last_seen  INTEGER NOT NULL
);

-- Rebuild mods without the data blob. Mod names are now globally unique, and
-- the version/hash describe what the hosting client currently serves.
CREATE TABLE mods_new (
    id             INTEGER PRIMARY KEY,
    user_id        INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name           TEXT NOT NULL UNIQUE,
    host_client_id INTEGER REFERENCES clients(id) ON DELETE SET NULL,
    version        TEXT,
    sha256         TEXT,
    size           INTEGER,
    updated_at     INTEGER NOT NULL DEFAULT (unixepoch())
);
INSERT OR IGNORE INTO mods_new (user_id, name) SELECT user_id, name FROM mods ORDER BY id;
DROP TABLE mods;
ALTER TABLE mods_new RENAME TO mods;
