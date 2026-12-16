-- An upstream transfer belongs to the backend, independent of any viewer.
CREATE TABLE backend_bandwidth (
    server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
    bps INTEGER NOT NULL CHECK (bps > 0),
    updated INTEGER NOT NULL DEFAULT (unixepoch())
);
