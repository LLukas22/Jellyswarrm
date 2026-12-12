-- Administrator-chosen library types, for backends whose library type is
-- missing or wrong and cannot be changed there. Applied over discovered types.
CREATE TABLE library_type_overrides (
    server_id INTEGER NOT NULL REFERENCES servers(id) ON DELETE CASCADE,
    original_library_id TEXT NOT NULL,
    collection_type TEXT NOT NULL,
    PRIMARY KEY (server_id, original_library_id)
);
