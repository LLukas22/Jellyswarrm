-- One account reads a library for everyone, so a host has one index. Start with
-- the most complete one there is.
CREATE TABLE statistics_host_index (
    server_id INTEGER PRIMARY KEY REFERENCES servers(id) ON DELETE CASCADE,
    items BLOB NOT NULL
);

INSERT INTO statistics_host_index(server_id, items)
SELECT server_id, items FROM (
    SELECT m.server_id, i.items, max(length(i.items))
    FROM statistics_index i
    JOIN server_mappings m ON m.id = i.mapping_id
    JOIN servers s ON s.id = m.server_id
    GROUP BY m.server_id
);

DROP TABLE statistics_index;
ALTER TABLE statistics_host_index RENAME TO statistics_index;
