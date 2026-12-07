-- Which version of which mod each client holds and can serve to peers.
-- Replaced wholesale on every heartbeat. Any online client whose copy matches
-- the mod's current hash is a valid download source, not just the host.
CREATE TABLE copies (
    client_id INTEGER NOT NULL REFERENCES clients(id) ON DELETE CASCADE,
    mod_id    INTEGER NOT NULL REFERENCES mods(id) ON DELETE CASCADE,
    sha256    TEXT NOT NULL,
    PRIMARY KEY (client_id, mod_id)
) WITHOUT ROWID;
