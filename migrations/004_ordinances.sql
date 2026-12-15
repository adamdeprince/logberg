CREATE INDEX ordinance_by_widget ON objects(json_extract(value,'$.widget'))
WHERE kind = 'ordinance_item';

INSERT OR IGNORE INTO search_dirty(kind, id)
SELECT kind, id FROM objects WHERE kind = 'ordinance_item';

DROP TRIGGER search_object_insert;
DROP TRIGGER search_object_update;
DROP TRIGGER search_object_delete;

CREATE TRIGGER search_object_insert AFTER INSERT ON objects
WHEN new.kind IN ('page', 'settings', 'document', 'record', 'ordinance_item')
BEGIN
    INSERT INTO search_dirty(kind, id)
    SELECT new.kind, new.id
    WHERE NOT EXISTS (SELECT 1 FROM search_dirty WHERE kind = new.kind AND id = new.id);
END;

CREATE TRIGGER search_object_update AFTER UPDATE OF value ON objects
WHEN new.kind IN ('page', 'settings', 'document', 'record', 'ordinance_item') AND old.value <> new.value
BEGIN
    INSERT INTO search_dirty(kind, id)
    SELECT new.kind, new.id
    WHERE NOT EXISTS (SELECT 1 FROM search_dirty WHERE kind = new.kind AND id = new.id);
END;

CREATE TRIGGER search_object_delete AFTER DELETE ON objects
WHEN old.kind IN ('page', 'settings', 'document', 'record', 'ordinance_item')
BEGIN
    INSERT INTO search_dirty(kind, id)
    SELECT old.kind, old.id
    WHERE NOT EXISTS (SELECT 1 FROM search_dirty WHERE kind = old.kind AND id = old.id);
END;
