DROP INDEX idx_media_mappings_named_entry;
ALTER TABLE media_mappings DROP COLUMN named_entry_id;
DROP TABLE named_entries;
