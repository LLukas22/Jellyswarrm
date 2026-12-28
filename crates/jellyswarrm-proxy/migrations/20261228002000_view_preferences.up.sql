CREATE TABLE library_view_preferences (
    user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    ordered_views TEXT,
    my_media_excludes TEXT
);
