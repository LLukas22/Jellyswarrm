CREATE TABLE inventory_statistics (
    server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
    report TEXT,
    previous_totals TEXT,
    scanned_at TEXT,
    issue TEXT
);
