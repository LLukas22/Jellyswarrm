-- Every user had their own copy of each library view: which titles are the same
-- on several servers, their provider IDs, and the ID a merged title is shown
-- under. Keep each view once. Users only differ in which items they see.
CREATE TABLE shared_catalog_scopes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_key TEXT NOT NULL UNIQUE,
    inventory_revision INTEGER NOT NULL DEFAULT 0
);

-- What backends reported, as lists of items. Users with the same access share
-- one, so `audience` names whose access a list reflects.
CREATE TABLE shared_catalog_sources (
    id INTEGER PRIMARY KEY,
    scope_id INTEGER NOT NULL REFERENCES shared_catalog_scopes(id) ON DELETE CASCADE,
    source_key TEXT NOT NULL,
    audience TEXT NOT NULL,
    server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    UNIQUE (scope_id, source_key, audience)
);
CREATE TABLE shared_catalog_sightings (
    source_id INTEGER NOT NULL REFERENCES shared_catalog_sources(id) ON DELETE CASCADE,
    media_mapping_id INTEGER NOT NULL REFERENCES media_mappings(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    PRIMARY KEY (source_id, media_mapping_id)
) WITHOUT ROWID;
CREATE TABLE shared_catalog_type_generations (
    source_id INTEGER NOT NULL REFERENCES shared_catalog_sources(id) ON DELETE CASCADE,
    media_kind TEXT NOT NULL,
    committed_generation INTEGER NOT NULL,
    PRIMARY KEY (source_id, media_kind)
) WITHOUT ROWID;

-- The lists each user reads.
CREATE TABLE movie_catalog_viewers (
    id INTEGER PRIMARY KEY,
    viewer TEXT NOT NULL,
    scope_id INTEGER NOT NULL REFERENCES shared_catalog_scopes(id) ON DELETE CASCADE,
    sources_generation INTEGER NOT NULL DEFAULT 0,
    UNIQUE (viewer, scope_id)
);
CREATE TABLE movie_catalog_viewer_sources (
    viewer_id INTEGER NOT NULL REFERENCES movie_catalog_viewers(id) ON DELETE CASCADE,
    source_id INTEGER NOT NULL REFERENCES shared_catalog_sources(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    PRIMARY KEY (viewer_id, source_id)
) WITHOUT ROWID;

-- A group exists once a title has several copies. `published` once somebody saw
-- them as one item, so that its ID stays in use.
CREATE TABLE shared_version_groups (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id INTEGER NOT NULL REFERENCES shared_catalog_scopes(id) ON DELETE CASCADE,
    published INTEGER NOT NULL DEFAULT 0,
    UNIQUE (scope_id, id)
);
CREATE TABLE shared_version_group_ids (
    virtual_media_id TEXT PRIMARY KEY,
    group_id INTEGER NOT NULL REFERENCES shared_version_groups(id) ON DELETE CASCADE,
    canonical INTEGER NOT NULL DEFAULT 1 CHECK (canonical IN (0, 1))
);
CREATE TABLE shared_version_group_aliases (
    scope_id INTEGER NOT NULL,
    group_id INTEGER NOT NULL,
    provider TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    PRIMARY KEY (scope_id, provider, provider_id),
    FOREIGN KEY (group_id, scope_id)
        REFERENCES shared_version_groups(id, scope_id) ON DELETE CASCADE
);
CREATE TABLE shared_version_members (
    scope_id INTEGER NOT NULL REFERENCES shared_catalog_scopes(id) ON DELETE CASCADE,
    media_mapping_id INTEGER NOT NULL REFERENCES media_mappings(id) ON DELETE CASCADE,
    group_id INTEGER,
    media_kind TEXT,
    aliases_generation INTEGER NOT NULL DEFAULT 0,
    sources_generation INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, media_mapping_id),
    UNIQUE (group_id, scope_id, media_mapping_id),
    FOREIGN KEY (group_id, scope_id) REFERENCES shared_version_groups(id, scope_id)
) WITHOUT ROWID;
CREATE TABLE shared_version_aliases (
    scope_id INTEGER NOT NULL,
    media_mapping_id INTEGER NOT NULL,
    provider TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    PRIMARY KEY (scope_id, media_mapping_id, provider, provider_id),
    FOREIGN KEY (scope_id, media_mapping_id)
        REFERENCES shared_version_members(scope_id, media_mapping_id) ON DELETE CASCADE
) WITHOUT ROWID;
CREATE TABLE shared_version_sources (
    scope_id INTEGER NOT NULL,
    group_id INTEGER NOT NULL,
    member_mapping_id INTEGER NOT NULL,
    source_mapping_id INTEGER NOT NULL REFERENCES media_mappings(id) ON DELETE CASCADE,
    PRIMARY KEY (scope_id, group_id, source_mapping_id),
    FOREIGN KEY (group_id, scope_id)
        REFERENCES shared_version_groups(id, scope_id) ON DELETE CASCADE,
    FOREIGN KEY (scope_id, group_id, member_mapping_id)
        REFERENCES shared_version_members(scope_id, group_id, media_mapping_id) ON DELETE CASCADE
) WITHOUT ROWID;

-- Old scopes were named `kind:library:user`, or `kind:user:library` for feeds.
-- Any other name belongs to no user and stays.
CREATE TEMP TABLE views (
    old_scope INTEGER PRIMARY KEY,
    scope_key TEXT NOT NULL,
    viewer TEXT,
    feed INTEGER NOT NULL,
    -- For the contents of a merged show or album: its group.
    container INTEGER,
    depth INTEGER NOT NULL DEFAULT 0
);
INSERT INTO views (old_scope, scope_key, viewer, feed, container)
SELECT id,
       CASE WHEN viewer IS NULL THEN scope_key ELSE kind || ':' || resource END,
       viewer, feed,
       CASE WHEN kind = 'aggregate' THEN
           (SELECT group_id FROM movie_version_group_ids WHERE virtual_media_id = resource)
       END
FROM (
    SELECT id, scope_key, kind, feed,
           CASE WHEN known THEN CASE WHEN feed THEN middle ELSE last END END AS viewer,
           CASE WHEN feed THEN last ELSE middle END AS resource
    FROM (
        SELECT id, scope_key, kind, middle, last,
               kind IN ('latest', 'search', 'resume', 'row', 'nextup') AS feed,
               middle != '' AND instr(last, ':') = 0 AND (
                   kind IN ('latest', 'search', 'resume', 'row', 'nextup')
                   OR kind IN ('configured', 'automatic', 'catalog', 'aggregate') AND last != ''
               ) AS known
        FROM (
            SELECT id, scope_key,
                   substr(scope_key, 1, instr(scope_key, ':') - 1) AS kind,
                   substr(rest, 1, instr(rest, ':') - 1) AS middle,
                   substr(rest, instr(rest, ':') + 1) AS last
            FROM (SELECT id, scope_key, substr(scope_key, instr(scope_key, ':') + 1) AS rest
                  FROM movie_catalog_scopes)
        )
    )
);
WITH RECURSIVE nested(old_scope, depth) AS (
    SELECT old_scope, 0 FROM views WHERE container IS NULL
    UNION ALL
    SELECT view.old_scope, nested.depth + 1
    FROM nested
    JOIN movie_version_groups g ON g.scope_id = nested.old_scope
    JOIN views view ON view.container = g.id
)
UPDATE views SET depth = (SELECT depth FROM nested WHERE nested.old_scope = views.old_scope)
WHERE container IS NOT NULL AND old_scope IN (SELECT old_scope FROM nested);

-- IDs that clients can know. The others were never given out.
CREATE TEMP TABLE known_groups (id INTEGER PRIMARY KEY);
INSERT INTO known_groups
SELECT id FROM movie_version_groups WHERE published
UNION SELECT group_id FROM movie_version_group_ids WHERE NOT canonical;

-- The oldest of the users' groups stands for all of them. The IDs of the others
-- lead to it from now on. A show's contents are named by the show's group, so
-- shows come first (`depth`).
CREATE TEMP TABLE shared_members (
    scope_key TEXT NOT NULL,
    media_mapping_id INTEGER NOT NULL,
    group_id INTEGER NOT NULL,
    PRIMARY KEY (scope_key, media_mapping_id)
) WITHOUT ROWID;
CREATE TEMP TABLE shared_groups (
    old_group INTEGER PRIMARY KEY,
    group_id INTEGER NOT NULL
);
CREATE TEMP TABLE depths (depth INTEGER PRIMARY KEY);
CREATE TEMP TRIGGER share_groups AFTER INSERT ON depths
BEGIN
    UPDATE views SET scope_key = 'aggregate:' || (
        SELECT ids.virtual_media_id FROM shared_groups
        JOIN movie_version_group_ids ids ON ids.group_id = shared_groups.group_id AND ids.canonical
        WHERE shared_groups.old_group = views.container
    )
    WHERE depth = NEW.depth
      AND container IN (SELECT old_group FROM shared_groups);

    INSERT INTO shared_members
    SELECT view.scope_key, member.media_mapping_id, MIN(member.group_id)
    FROM views view
    JOIN movie_version_members member ON member.scope_id = view.old_scope
    JOIN known_groups known ON known.id = member.group_id
    WHERE view.depth = NEW.depth
    GROUP BY view.scope_key, member.media_mapping_id;

    INSERT INTO shared_groups
    SELECT member.group_id,
           CASE WHEN MAX(shared.group_id = member.group_id) THEN member.group_id
                ELSE MIN(shared.group_id) END
    FROM views view
    JOIN movie_version_members member ON member.scope_id = view.old_scope
    JOIN shared_members shared ON shared.scope_key = view.scope_key
        AND shared.media_mapping_id = member.media_mapping_id
    JOIN known_groups known ON known.id = member.group_id
    WHERE view.depth = NEW.depth
    GROUP BY member.group_id;
END;
INSERT INTO depths SELECT DISTINCT depth FROM views ORDER BY depth;

INSERT INTO shared_catalog_scopes (id, scope_key)
SELECT MIN(old_scope), scope_key FROM views GROUP BY scope_key;

INSERT INTO shared_version_groups (id, scope_id, published)
SELECT shared.group_id, scope.id, MAX(g.published)
FROM shared_groups shared
JOIN movie_version_groups g ON g.id = shared.old_group
JOIN views view ON view.old_scope = g.scope_id
JOIN shared_catalog_scopes scope ON scope.scope_key = view.scope_key
GROUP BY shared.group_id;

INSERT INTO shared_version_group_ids (virtual_media_id, group_id, canonical)
SELECT ids.virtual_media_id, shared.group_id,
       ids.canonical AND ids.group_id = shared.group_id
FROM movie_version_group_ids ids
JOIN shared_groups shared ON shared.old_group = ids.group_id;

INSERT OR IGNORE INTO shared_version_group_aliases (scope_id, group_id, provider, provider_id)
SELECT g.scope_id, g.id, alias.provider, alias.provider_id
FROM shared_version_groups g
JOIN movie_version_group_aliases alias ON alias.group_id = g.id;

-- What is known of an item is the same for everybody. Take the latest.
CREATE TEMP TABLE latest_members (
    scope_id INTEGER NOT NULL,
    media_mapping_id INTEGER NOT NULL,
    old_scope INTEGER NOT NULL,
    PRIMARY KEY (scope_id, media_mapping_id)
) WITHOUT ROWID;
INSERT INTO latest_members
SELECT scope_id, media_mapping_id, old_scope FROM (
    SELECT scope.id AS scope_id, member.media_mapping_id, view.old_scope,
           MAX(member.aliases_generation)
    FROM views view
    JOIN shared_catalog_scopes scope ON scope.scope_key = view.scope_key
    JOIN movie_version_members member ON member.scope_id = view.old_scope
    GROUP BY scope.id, member.media_mapping_id
);

INSERT INTO shared_version_members
SELECT latest.scope_id, latest.media_mapping_id, shared.group_id, member.media_kind,
       member.aliases_generation, member.sources_generation
FROM latest_members latest
JOIN shared_catalog_scopes scope ON scope.id = latest.scope_id
JOIN movie_version_members member ON member.scope_id = latest.old_scope
    AND member.media_mapping_id = latest.media_mapping_id
LEFT JOIN shared_members shared ON shared.scope_key = scope.scope_key
    AND shared.media_mapping_id = latest.media_mapping_id;

INSERT INTO shared_version_aliases
SELECT latest.scope_id, latest.media_mapping_id, alias.provider, alias.provider_id
FROM latest_members latest
JOIN movie_version_aliases alias ON alias.scope_id = latest.old_scope
    AND alias.media_mapping_id = latest.media_mapping_id;

INSERT OR IGNORE INTO shared_version_sources
SELECT member.scope_id, member.group_id, route.member_mapping_id, route.source_mapping_id
FROM movie_version_sources route
JOIN views view ON view.old_scope = route.scope_id
JOIN shared_catalog_scopes scope ON scope.scope_key = view.scope_key
JOIN shared_version_members member ON member.scope_id = scope.id
    AND member.media_mapping_id = route.member_mapping_id
WHERE member.group_id IS NOT NULL;

-- Users who saw the same items share the list, except in feeds, which follow
-- what each of them watches.
CREATE TEMP TABLE shared_lists (
    old_source INTEGER PRIMARY KEY,
    source_id INTEGER NOT NULL,
    scope_id INTEGER NOT NULL,
    viewer TEXT
);
INSERT INTO shared_lists
SELECT id,
       MIN(id) OVER (PARTITION BY scope_id, source_key, server_id, items, item_sum, item_mix,
                     CASE WHEN feed THEN viewer END),
       scope_id, viewer
FROM (
    SELECT source.id, source.source_key, source.server_id, scope.id AS scope_id,
           view.viewer, view.feed,
           COUNT(sighting.media_mapping_id) AS items,
           SUM(sighting.media_mapping_id) AS item_sum,
           SUM(sighting.media_mapping_id * sighting.media_mapping_id % 1000003) AS item_mix
    FROM movie_catalog_sources source
    JOIN views view ON view.old_scope = source.scope_id
    JOIN shared_catalog_scopes scope ON scope.scope_key = view.scope_key
    LEFT JOIN movie_catalog_sightings sighting ON sighting.source_id = source.id
    GROUP BY source.id
);

-- A list only one user saw is their own. They have several of a library if they
-- opened a show under more than one of its IDs, so only the latest is.
INSERT INTO shared_catalog_sources (id, scope_id, source_key, audience, server_id)
SELECT id, scope_id, source_key,
       CASE WHEN viewer IS NOT NULL
                AND id = MAX(id) OVER (PARTITION BY scope_id, source_key, viewer)
            THEN 'viewer:' || viewer
            ELSE 'before-sharing:' || id END,
       server_id
FROM (
    SELECT source.id, list.scope_id, source.source_key, source.server_id,
           CASE WHEN COUNT(list.viewer) = 1 THEN MAX(list.viewer) END AS viewer
    FROM shared_lists list
    JOIN movie_catalog_sources source ON source.id = list.source_id
    GROUP BY source.id
);

INSERT INTO shared_catalog_sightings (source_id, media_mapping_id, generation)
SELECT sighting.source_id, sighting.media_mapping_id, sighting.generation
FROM shared_catalog_sources source
JOIN movie_catalog_sightings sighting ON sighting.source_id = source.id;

INSERT INTO movie_catalog_viewers (viewer, scope_id, sources_generation)
SELECT view.viewer, scope.id, MAX(old.sources_generation)
FROM views view
JOIN shared_catalog_scopes scope ON scope.scope_key = view.scope_key
JOIN movie_catalog_scopes old ON old.id = view.old_scope
WHERE view.viewer IS NOT NULL
GROUP BY view.viewer, scope.id;

INSERT OR IGNORE INTO movie_catalog_viewer_sources (viewer_id, source_id, generation)
SELECT viewer.id, list.source_id, 0
FROM shared_lists list
JOIN movie_catalog_viewers viewer ON viewer.viewer = list.viewer
    AND viewer.scope_id = list.scope_id;

DROP TRIGGER temp.share_groups;
DROP TABLE temp.shared_lists;
DROP TABLE temp.latest_members;
DROP TABLE temp.depths;
DROP TABLE temp.shared_groups;
DROP TABLE temp.shared_members;
DROP TABLE temp.known_groups;
DROP TABLE temp.views;

DROP TRIGGER invalidate_inventory_on_server_delete;
DROP TABLE movie_version_sources;
DROP TABLE movie_version_group_aliases;
DROP TABLE movie_version_group_ids;
DROP TABLE movie_version_aliases;
DROP TABLE movie_catalog_sightings;
DROP TABLE movie_catalog_type_generations;
DROP TABLE movie_catalog_sources;
DROP TABLE movie_version_members;
DROP TABLE movie_version_groups;
DROP TABLE movie_catalog_scopes;

ALTER TABLE shared_catalog_scopes RENAME TO movie_catalog_scopes;
ALTER TABLE shared_catalog_sources RENAME TO movie_catalog_sources;
ALTER TABLE shared_catalog_sightings RENAME TO movie_catalog_sightings;
ALTER TABLE shared_catalog_type_generations RENAME TO movie_catalog_type_generations;
ALTER TABLE shared_version_groups RENAME TO movie_version_groups;
ALTER TABLE shared_version_group_ids RENAME TO movie_version_group_ids;
ALTER TABLE shared_version_group_aliases RENAME TO movie_version_group_aliases;
ALTER TABLE shared_version_members RENAME TO movie_version_members;
ALTER TABLE shared_version_aliases RENAME TO movie_version_aliases;
ALTER TABLE shared_version_sources RENAME TO movie_version_sources;

CREATE INDEX idx_movie_catalog_sources_server ON movie_catalog_sources(server_id);
CREATE INDEX idx_movie_catalog_sightings_member ON movie_catalog_sightings(media_mapping_id);
CREATE INDEX idx_movie_catalog_viewers_scope ON movie_catalog_viewers(scope_id);
CREATE INDEX idx_movie_catalog_viewer_sources_source ON movie_catalog_viewer_sources(source_id);
CREATE UNIQUE INDEX idx_movie_version_group_canonical_id
ON movie_version_group_ids(group_id) WHERE canonical = 1;
CREATE INDEX idx_movie_version_group_ids_group ON movie_version_group_ids(group_id);
CREATE INDEX idx_movie_version_group_aliases_group ON movie_version_group_aliases(group_id);
CREATE INDEX idx_movie_version_members_mapping_group
ON movie_version_members(media_mapping_id, group_id);
CREATE INDEX idx_movie_version_sources_by_source ON movie_version_sources(source_mapping_id);
CREATE INDEX idx_movie_version_sources_by_member
ON movie_version_sources(member_mapping_id, scope_id);

-- Items somebody can see.
CREATE VIEW movie_catalog_active AS
SELECT source.scope_id, sighting.media_mapping_id
FROM movie_catalog_sightings sighting
JOIN movie_catalog_sources source ON source.id = sighting.source_id;

-- Items one viewer can see.
CREATE VIEW movie_catalog_seen AS
SELECT viewer.viewer, viewer.scope_id, sighting.media_mapping_id
FROM movie_catalog_viewers viewer
JOIN movie_catalog_viewer_sources reads ON reads.viewer_id = viewer.id
JOIN movie_catalog_sightings sighting ON sighting.source_id = reads.source_id;

CREATE TRIGGER invalidate_inventory_on_server_delete AFTER DELETE ON servers
BEGIN
    UPDATE movie_catalog_scopes SET inventory_revision = inventory_revision + 1;
END;
CREATE TRIGGER forget_catalog_viewer AFTER DELETE ON users
BEGIN
    DELETE FROM movie_catalog_viewers WHERE viewer = OLD.id;
END;
CREATE TRIGGER drop_unread_catalog_source AFTER DELETE ON movie_catalog_viewer_sources
WHEN NOT EXISTS (SELECT 1 FROM movie_catalog_viewer_sources WHERE source_id = OLD.source_id)
BEGIN
    DELETE FROM movie_catalog_sources WHERE id = OLD.source_id;
END;

-- These repeat the table's own unique indexes, and nothing looks up provider keys.
DROP INDEX idx_media_mappings_virtual_id;
DROP INDEX idx_media_mappings_original_server;
DROP INDEX idx_media_mappings_provider_key;
