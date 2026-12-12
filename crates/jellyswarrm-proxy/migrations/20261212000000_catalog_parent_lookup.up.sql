-- Parent navigation starts from a mapping, before its catalog scope is known.
CREATE INDEX idx_movie_version_members_mapping_group
ON movie_version_members (media_mapping_id, group_id);
