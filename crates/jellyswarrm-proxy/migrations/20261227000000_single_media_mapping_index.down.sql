CREATE UNIQUE INDEX idx_media_mappings_original_url
ON media_mappings (original_media_id, server_url);
CREATE UNIQUE INDEX idx_media_mappings_original_server_id
ON media_mappings (original_media_id, server_id);
CREATE INDEX idx_media_mappings_server_id ON media_mappings (server_id);
DROP INDEX idx_media_mappings_server_original;
