DELETE FROM inventory_statistics;
ALTER TABLE inventory_statistics DROP COLUMN files;
DROP TABLE statistics_index;
