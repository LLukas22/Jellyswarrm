-- Per-user, per-server library access policies (allow all vs explicit allowlist).
CREATE TABLE user_server_library_policies (
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    allow_all_libraries BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (user_id, server_id)
);

CREATE TABLE user_server_allowed_libraries (
    user_id TEXT NOT NULL,
    server_id INTEGER NOT NULL,
    original_library_id TEXT NOT NULL,
    PRIMARY KEY (user_id, server_id, original_library_id),
    FOREIGN KEY (user_id, server_id)
        REFERENCES user_server_library_policies(user_id, server_id)
        ON DELETE CASCADE
);

CREATE INDEX idx_user_server_allowed_libraries_lookup
    ON user_server_allowed_libraries(user_id, server_id);
