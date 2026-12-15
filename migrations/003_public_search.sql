CREATE TABLE search_dirty (
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    PRIMARY KEY (kind, id)
) WITHOUT ROWID;

CREATE TABLE search_entries (
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    language TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    PRIMARY KEY (kind, id, language)
) WITHOUT ROWID;

CREATE INDEX search_by_fingerprint ON search_entries(fingerprint);
CREATE INDEX search_by_language ON search_entries(language);

CREATE TABLE search_vectors (
    fingerprint TEXT NOT NULL,
    model TEXT NOT NULL,
    embedding BLOB NOT NULL,
    PRIMARY KEY (fingerprint, model)
) WITHOUT ROWID;

INSERT INTO search_dirty(kind, id)
SELECT kind, id FROM objects WHERE kind IN ('page', 'settings', 'document', 'record');

CREATE TRIGGER search_object_insert AFTER INSERT ON objects
WHEN new.kind IN ('page', 'settings', 'document', 'record')
BEGIN
    INSERT INTO search_dirty(kind, id)
    SELECT new.kind, new.id
    WHERE NOT EXISTS (SELECT 1 FROM search_dirty WHERE kind = new.kind AND id = new.id);
END;

CREATE TRIGGER search_object_update AFTER UPDATE OF value ON objects
WHEN new.kind IN ('page', 'settings', 'document', 'record') AND old.value <> new.value
BEGIN
    INSERT INTO search_dirty(kind, id)
    SELECT new.kind, new.id
    WHERE NOT EXISTS (SELECT 1 FROM search_dirty WHERE kind = new.kind AND id = new.id);
END;

CREATE TRIGGER search_object_delete AFTER DELETE ON objects
WHEN old.kind IN ('page', 'settings', 'document', 'record')
BEGIN
    INSERT INTO search_dirty(kind, id)
    SELECT old.kind, old.id
    WHERE NOT EXISTS (SELECT 1 FROM search_dirty WHERE kind = old.kind AND id = old.id);
END;
