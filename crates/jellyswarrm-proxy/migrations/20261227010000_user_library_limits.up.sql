-- The only libraries of a server that a user sees. Without a row they see all.
CREATE TABLE user_library_limits (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    library_ids TEXT NOT NULL, -- JSON array
    PRIMARY KEY (user_id, server_id)
);
