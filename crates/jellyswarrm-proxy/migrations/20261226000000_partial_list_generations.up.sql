-- Seasons and episodes that only rows such as Latest list no longer say when they
-- were seen. A later row could not replace what an earlier release stored of them.
UPDATE movie_version_members SET aliases_generation = 0
WHERE media_kind IN ('season', 'episode') AND NOT EXISTS (
    SELECT 1 FROM movie_catalog_sources source
    JOIN movie_catalog_type_generations listed ON listed.source_id = source.id
    WHERE source.scope_id = movie_version_members.scope_id
      AND listed.media_kind = movie_version_members.media_kind);
