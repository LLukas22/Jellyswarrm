-- An older partial inventory can commit without advancing the generation.
-- Use a separate revision to validate plans prepared outside the writer.
ALTER TABLE movie_catalog_scopes ADD COLUMN inventory_revision INTEGER NOT NULL DEFAULT 0;

-- Deleting a server cascades into memberships and sightings, even when
-- another backend still has a sighting for the same group.
CREATE TRIGGER invalidate_inventory_on_server_delete AFTER DELETE ON servers
BEGIN
    UPDATE movie_catalog_scopes SET inventory_revision = inventory_revision + 1;
END;

-- Merges redirect every historical ID, including noncanonical IDs that
-- SQLite cannot find through the partial canonical index.
CREATE INDEX idx_movie_version_group_ids_group ON movie_version_group_ids(group_id);
