-- Titles and counts now come from the local index, one inventory per linked
-- account. Scans keep only what the index lacks: sizes and video formats.
CREATE TABLE statistics_index (
    mapping_id INTEGER PRIMARY KEY REFERENCES server_mappings(id) ON DELETE CASCADE,
    items BLOB NOT NULL
);

DELETE FROM inventory_statistics;
ALTER TABLE inventory_statistics ADD COLUMN files BLOB;
