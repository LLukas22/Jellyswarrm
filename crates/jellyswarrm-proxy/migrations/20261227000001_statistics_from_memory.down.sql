CREATE TABLE statistics_index (
    server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
    items BLOB NOT NULL
);
