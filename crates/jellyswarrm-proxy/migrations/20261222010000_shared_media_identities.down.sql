-- One user of each shared view gets it back. The others' follow with their next scan.
CREATE TABLE viewer_catalog_scopes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_key TEXT NOT NULL UNIQUE,
    committed_generation INTEGER NOT NULL DEFAULT 0,
    sources_generation INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    inventory_revision INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE viewer_catalog_sources (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id INTEGER NOT NULL,
    source_key TEXT NOT NULL,
    server_id INTEGER NOT NULL,
    committed_generation INTEGER NOT NULL DEFAULT 0,
    UNIQUE (id, scope_id),
    UNIQUE (scope_id, source_key),
    FOREIGN KEY (scope_id) REFERENCES viewer_catalog_scopes(id) ON DELETE CASCADE,
    FOREIGN KEY (server_id) REFERENCES servers(id) ON DELETE CASCADE
);
CREATE TABLE viewer_version_groups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id INTEGER NOT NULL,
    published INTEGER NOT NULL DEFAULT 0,
    ambiguous INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (id, scope_id),
    FOREIGN KEY (scope_id) REFERENCES viewer_catalog_scopes(id) ON DELETE CASCADE
);
CREATE TABLE viewer_version_group_ids (
    virtual_media_id TEXT PRIMARY KEY,
    group_id INTEGER NOT NULL,
    canonical INTEGER NOT NULL DEFAULT 1 CHECK (canonical IN (0, 1)),
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (group_id) REFERENCES viewer_version_groups(id) ON DELETE CASCADE
);
CREATE TABLE viewer_version_group_aliases (
    scope_id INTEGER NOT NULL,
    group_id INTEGER NOT NULL,
    provider TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    PRIMARY KEY (scope_id, provider, provider_id),
    FOREIGN KEY (group_id, scope_id)
        REFERENCES viewer_version_groups(id, scope_id) ON DELETE CASCADE
);
CREATE TABLE viewer_version_members (
    scope_id INTEGER NOT NULL,
    media_mapping_id INTEGER NOT NULL,
    group_id INTEGER,
    aliases_generation INTEGER NOT NULL DEFAULT 0,
    sources_generation INTEGER NOT NULL DEFAULT 0,
    observed_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    media_kind TEXT,
    PRIMARY KEY (scope_id, media_mapping_id),
    UNIQUE (scope_id, group_id, media_mapping_id),
    FOREIGN KEY (scope_id) REFERENCES viewer_catalog_scopes(id) ON DELETE CASCADE,
    FOREIGN KEY (media_mapping_id) REFERENCES media_mappings(id) ON DELETE CASCADE,
    FOREIGN KEY (group_id, scope_id) REFERENCES viewer_version_groups(id, scope_id)
);
CREATE TABLE viewer_version_aliases (
    scope_id INTEGER NOT NULL,
    media_mapping_id INTEGER NOT NULL,
    provider TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    PRIMARY KEY (scope_id, media_mapping_id, provider, provider_id),
    FOREIGN KEY (scope_id, media_mapping_id)
        REFERENCES viewer_version_members(scope_id, media_mapping_id) ON DELETE CASCADE
);
CREATE TABLE viewer_version_sources (
    scope_id INTEGER NOT NULL,
    group_id INTEGER NOT NULL,
    member_mapping_id INTEGER NOT NULL,
    source_mapping_id INTEGER NOT NULL,
    observed_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (scope_id, group_id, source_mapping_id),
    FOREIGN KEY (group_id, scope_id)
        REFERENCES viewer_version_groups(id, scope_id) ON DELETE CASCADE,
    FOREIGN KEY (scope_id, group_id, member_mapping_id)
        REFERENCES viewer_version_members(scope_id, group_id, media_mapping_id) ON DELETE CASCADE,
    FOREIGN KEY (source_mapping_id) REFERENCES media_mappings(id) ON DELETE CASCADE
);
CREATE TABLE viewer_catalog_sightings (
    source_id INTEGER NOT NULL,
    scope_id INTEGER NOT NULL,
    media_mapping_id INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    PRIMARY KEY (source_id, media_mapping_id),
    FOREIGN KEY (source_id, scope_id)
        REFERENCES viewer_catalog_sources(id, scope_id) ON DELETE CASCADE,
    FOREIGN KEY (scope_id, media_mapping_id)
        REFERENCES viewer_version_members(scope_id, media_mapping_id) ON DELETE CASCADE
);
CREATE TABLE viewer_catalog_type_generations (
    source_id INTEGER NOT NULL,
    media_kind TEXT NOT NULL,
    committed_generation INTEGER NOT NULL,
    PRIMARY KEY (source_id, media_kind),
    FOREIGN KEY (source_id) REFERENCES viewer_catalog_sources(id) ON DELETE CASCADE
);

INSERT INTO viewer_catalog_scopes (id, scope_key, sources_generation, inventory_revision)
SELECT scope.id,
       CASE WHEN viewer.id IS NULL THEN scope.scope_key
            WHEN substr(scope.scope_key, 1, instr(scope.scope_key, ':') - 1)
                IN ('latest', 'search', 'resume', 'row', 'nextup')
            THEN replace(scope.scope_key, ':', ':' || viewer.viewer || ':')
            ELSE scope.scope_key || ':' || viewer.viewer END,
       coalesce(viewer.sources_generation, 0), scope.inventory_revision
FROM movie_catalog_scopes scope
LEFT JOIN movie_catalog_viewers viewer ON viewer.id =
    (SELECT MIN(id) FROM movie_catalog_viewers WHERE scope_id = scope.id);
-- A user can have read several lists of a library, which become one.
CREATE TEMP TABLE kept_lists AS
SELECT source.id AS source_id,
       MIN(source.id) OVER (PARTITION BY source.scope_id, source.source_key) AS kept_id
FROM movie_catalog_sources source
WHERE source.id IN (
    SELECT source_id FROM movie_catalog_viewer_sources
    WHERE viewer_id IN (SELECT MIN(id) FROM movie_catalog_viewers GROUP BY scope_id)
) OR source.scope_id NOT IN (SELECT scope_id FROM movie_catalog_viewers);
INSERT INTO viewer_catalog_sources (id, scope_id, source_key, server_id)
SELECT source.id, source.scope_id, source.source_key, source.server_id
FROM movie_catalog_sources source
WHERE source.id IN (SELECT kept_id FROM kept_lists);
INSERT INTO viewer_version_groups (id, scope_id, published)
SELECT id, scope_id, published FROM movie_version_groups;
INSERT INTO viewer_version_group_ids (virtual_media_id, group_id, canonical)
SELECT virtual_media_id, group_id, canonical FROM movie_version_group_ids;
INSERT INTO viewer_version_group_aliases SELECT * FROM movie_version_group_aliases;
INSERT INTO viewer_version_members
    (scope_id, media_mapping_id, group_id, aliases_generation, sources_generation, media_kind)
SELECT scope_id, media_mapping_id, group_id, aliases_generation, sources_generation, media_kind
FROM movie_version_members;
INSERT INTO viewer_version_aliases SELECT * FROM movie_version_aliases;
INSERT INTO viewer_version_sources (scope_id, group_id, member_mapping_id, source_mapping_id)
SELECT scope_id, group_id, member_mapping_id, source_mapping_id FROM movie_version_sources;
INSERT INTO viewer_catalog_sightings (source_id, scope_id, media_mapping_id, generation)
SELECT source.id, source.scope_id, sighting.media_mapping_id, MAX(sighting.generation)
FROM kept_lists list
JOIN viewer_catalog_sources source ON source.id = list.kept_id
JOIN movie_catalog_sightings sighting ON sighting.source_id = list.source_id
GROUP BY source.id, sighting.media_mapping_id;
DROP TABLE temp.kept_lists;

DROP VIEW movie_catalog_seen;
DROP VIEW movie_catalog_active;
DROP TRIGGER drop_unread_catalog_source;
DROP TRIGGER forget_catalog_viewer;
DROP TRIGGER invalidate_inventory_on_server_delete;
DROP TABLE movie_version_sources;
DROP TABLE movie_version_group_aliases;
DROP TABLE movie_version_group_ids;
DROP TABLE movie_version_aliases;
DROP TABLE movie_catalog_viewer_sources;
DROP TABLE movie_catalog_viewers;
DROP TABLE movie_catalog_sightings;
DROP TABLE movie_catalog_type_generations;
DROP TABLE movie_catalog_sources;
DROP TABLE movie_version_members;
DROP TABLE movie_version_groups;
DROP TABLE movie_catalog_scopes;

ALTER TABLE viewer_catalog_scopes RENAME TO movie_catalog_scopes;
ALTER TABLE viewer_catalog_sources RENAME TO movie_catalog_sources;
ALTER TABLE viewer_catalog_sightings RENAME TO movie_catalog_sightings;
ALTER TABLE viewer_catalog_type_generations RENAME TO movie_catalog_type_generations;
ALTER TABLE viewer_version_groups RENAME TO movie_version_groups;
ALTER TABLE viewer_version_group_ids RENAME TO movie_version_group_ids;
ALTER TABLE viewer_version_group_aliases RENAME TO movie_version_group_aliases;
ALTER TABLE viewer_version_members RENAME TO movie_version_members;
ALTER TABLE viewer_version_aliases RENAME TO movie_version_aliases;
ALTER TABLE viewer_version_sources RENAME TO movie_version_sources;

CREATE INDEX idx_movie_catalog_sightings_member
ON movie_catalog_sightings (scope_id, media_mapping_id);
CREATE INDEX idx_movie_version_alias_lookup
ON movie_version_aliases (scope_id, provider, provider_id);
CREATE INDEX idx_movie_version_group_aliases_group
ON movie_version_group_aliases (group_id);
CREATE UNIQUE INDEX idx_movie_version_group_canonical_id
ON movie_version_group_ids (group_id) WHERE canonical = 1;
CREATE INDEX idx_movie_version_group_ids_group ON movie_version_group_ids(group_id);
CREATE INDEX idx_movie_version_members_group ON movie_version_members (group_id);
CREATE INDEX idx_movie_version_members_mapping_group
ON movie_version_members (media_mapping_id, group_id);
CREATE INDEX idx_movie_version_sources_member
ON movie_version_sources (scope_id, group_id, member_mapping_id);
CREATE INDEX idx_movie_version_sources_by_source ON movie_version_sources(source_mapping_id);
CREATE INDEX idx_movie_version_sources_by_member
ON movie_version_sources(member_mapping_id, scope_id);
CREATE TRIGGER invalidate_inventory_on_server_delete AFTER DELETE ON servers
BEGIN
    UPDATE movie_catalog_scopes SET inventory_revision = inventory_revision + 1;
END;

CREATE INDEX idx_media_mappings_virtual_id ON media_mappings(virtual_media_id);
CREATE INDEX idx_media_mappings_original_server ON media_mappings(original_media_id, server_url);
CREATE INDEX idx_media_mappings_provider_key ON media_mappings (provider_key);
