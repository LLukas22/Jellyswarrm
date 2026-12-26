-- Jellyfin identifies genres, studios, people and years by name, so an entry has
-- one client-facing ID on all servers. Entries outlive the servers that name
-- them, which keeps that ID stable.
CREATE TABLE named_entries (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    name_key TEXT NOT NULL,
    virtual_media_id TEXT NOT NULL UNIQUE,
    UNIQUE (kind, name_key)
);

-- Set once, when a server first names the item, and never changed.
ALTER TABLE media_mappings ADD COLUMN named_entry_id INTEGER REFERENCES named_entries(id);
CREATE INDEX idx_media_mappings_named_entry
ON media_mappings (named_entry_id) WHERE named_entry_id IS NOT NULL;
