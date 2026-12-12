-- A viewer inventory owns availability. A published automatic ID only names
-- the group. Generation zero records positive sightings before a complete scan.
ALTER TABLE library_viewer_members ADD COLUMN merge_key TEXT;
CREATE INDEX idx_viewer_library_merge ON library_viewer_members(user_id, merge_key);

-- Carry over exact per-viewer routes. Do not infer access from the global
-- discovery board or restore a member absent from a complete inventory.
INSERT OR IGNORE INTO library_viewer_inventories(user_id, server_id, generation)
SELECT DISTINCT user_id, server_id, 0 FROM automatic_library_members;

INSERT INTO library_viewer_members(user_id, server_id, original_library_id, collection_type, merge_key)
SELECT a.user_id, a.server_id, m.original_media_id,
       substr(g.collection_type, 1, instr(g.collection_type || ':', ':') - 1), g.collection_type
FROM automatic_library_members a
JOIN merged_libraries g ON g.virtual_id = a.automatic_virtual_id
JOIN media_mappings m ON m.virtual_media_id = a.virtual_library_id AND m.server_id = a.server_id
JOIN library_viewer_inventories i ON i.user_id = a.user_id AND i.server_id = a.server_id
LEFT JOIN library_viewer_members v ON v.user_id = a.user_id AND v.server_id = a.server_id
    AND v.original_library_id = m.original_media_id
WHERE i.generation = 0 OR v.original_library_id IS NOT NULL
ON CONFLICT(user_id, server_id, original_library_id) DO UPDATE SET merge_key = excluded.merge_key
WHERE library_viewer_members.collection_type = excluded.collection_type COLLATE NOCASE;

DROP TABLE automatic_library_members;
