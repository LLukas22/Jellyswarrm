CREATE TABLE automatic_library_members (
    automatic_virtual_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    virtual_library_id TEXT NOT NULL,
    PRIMARY KEY (automatic_virtual_id, user_id, server_id, virtual_library_id),
    FOREIGN KEY (automatic_virtual_id, user_id)
        REFERENCES automatic_library_snapshots(automatic_virtual_id, user_id)
        ON DELETE CASCADE
);

CREATE INDEX idx_automatic_library_members_lookup
    ON automatic_library_members (automatic_virtual_id, user_id);

INSERT INTO automatic_library_members(automatic_virtual_id, user_id, server_id, virtual_library_id)
SELECT s.automatic_virtual_id, v.user_id, v.server_id, m.virtual_media_id
FROM library_viewer_members v
JOIN merged_libraries g ON g.collection_type = v.merge_key
JOIN automatic_library_snapshots s ON s.user_id = v.user_id AND s.automatic_virtual_id = g.virtual_id
JOIN media_mappings m ON m.server_id = v.server_id AND m.original_media_id = v.original_library_id;

DELETE FROM library_viewer_inventories WHERE generation = 0;
DROP INDEX idx_viewer_library_merge;
ALTER TABLE library_viewer_members DROP COLUMN merge_key;
