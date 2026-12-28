-- no-transaction
-- Every new item was written to three indexes on its backend ID or server. Backend
-- IDs are random, so each of them cost another page for nearly every item. One
-- index answers all of these lookups. The oldest is part of the table, which
-- therefore has to be written anew. Other tables refer to its rows, which must not
-- go with the old table, and foreign keys can only be switched off outside of a
-- transaction.
PRAGMA foreign_keys = OFF;
BEGIN IMMEDIATE;

CREATE TABLE new_media_mappings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    virtual_media_id TEXT NOT NULL UNIQUE,
    original_media_id TEXT NOT NULL,
    server_url TEXT NOT NULL,
    created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
    server_id INTEGER REFERENCES servers(id) ON DELETE CASCADE,
    provider_key TEXT,
    named_entry_id INTEGER REFERENCES named_entries(id)
);
INSERT INTO new_media_mappings (id, virtual_media_id, original_media_id, server_url,
                                created_at, server_id, provider_key, named_entry_id)
SELECT id, virtual_media_id, original_media_id, server_url,
       created_at, server_id, provider_key, named_entry_id
FROM media_mappings ORDER BY id;

-- Saved libraries are named after the newest item there ever was.
DELETE FROM sqlite_sequence WHERE name = 'new_media_mappings';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'new_media_mappings', seq FROM sqlite_sequence WHERE name = 'media_mappings';

DROP TABLE media_mappings;
ALTER TABLE new_media_mappings RENAME TO media_mappings;

CREATE UNIQUE INDEX idx_media_mappings_server_original
ON media_mappings (server_id, original_media_id);
CREATE INDEX idx_media_mappings_named_entry
ON media_mappings (named_entry_id) WHERE named_entry_id IS NOT NULL;

COMMIT;
PRAGMA foreign_keys = ON;
