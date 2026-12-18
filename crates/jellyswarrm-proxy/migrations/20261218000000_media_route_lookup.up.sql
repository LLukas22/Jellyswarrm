-- Playback requests start from a mapping ID, before the scope or group is known.
CREATE INDEX idx_movie_version_sources_by_source ON movie_version_sources(source_mapping_id);
CREATE INDEX idx_movie_version_sources_by_member ON movie_version_sources(member_mapping_id, scope_id);
