-- What each linked account sees on its host, from the catalog index.
CREATE TABLE statistics_index (
    mapping_id INTEGER PRIMARY KEY REFERENCES server_mappings(id) ON DELETE CASCADE,
    items BLOB NOT NULL
);

-- Each host's last scan. `files` holds what the index lacks: sizes and video
-- formats.
CREATE TABLE statistics_scans (
    server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
    report TEXT,
    files BLOB,
    previous_totals TEXT,
    scanned_at TEXT,
    issue TEXT
);
