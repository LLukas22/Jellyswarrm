-- The local speed test has no backend. Never attribute it to the default server.
CREATE TABLE bandwidth_profiles (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    device_id TEXT NOT NULL,
    device TEXT NOT NULL,
    server_id INTEGER REFERENCES servers(id) ON DELETE CASCADE,
    mode TEXT NOT NULL,
    signal TEXT NOT NULL,
    bps INTEGER NOT NULL CHECK (bps > 0),
    samples INTEGER NOT NULL DEFAULT 1,
    updated INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE UNIQUE INDEX bandwidth_path ON bandwidth_profiles
    (user_id, device_id, ifnull(server_id, 0), mode, signal);
CREATE INDEX bandwidth_recent ON bandwidth_profiles(updated);
