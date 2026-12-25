-- An administrator can show single movies and series in another virtual
-- library. A row moves one server's copy out of its own library.
CREATE TABLE title_placements (
    server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    original_item_id TEXT NOT NULL,
    original_library_id TEXT NOT NULL,
    group_virtual_id TEXT NOT NULL REFERENCES library_groups(virtual_id) ON DELETE CASCADE,
    PRIMARY KEY (server_id, original_item_id)
);
CREATE INDEX idx_title_placements_group ON title_placements(group_virtual_id);
