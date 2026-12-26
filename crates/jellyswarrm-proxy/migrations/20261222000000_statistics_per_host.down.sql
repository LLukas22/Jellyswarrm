-- The next scan of each account fills it.
DROP TABLE statistics_index;
CREATE TABLE statistics_index (
    mapping_id INTEGER PRIMARY KEY REFERENCES server_mappings(id) ON DELETE CASCADE,
    items BLOB NOT NULL
);
