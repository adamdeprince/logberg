CREATE INDEX draft_uploads_by_digest ON objects(json_extract(value, '$.asset')) WHERE kind='draft_asset';
CREATE INDEX document_assets_by_digest ON objects(json_extract(value, '$.asset')) WHERE kind='document';
CREATE INDEX unattached_uploads_by_actor ON events(json_extract(event, '$.actor'))
    WHERE json_extract(event, '$.operation')='upload asset';

CREATE TABLE published_asset_digests (
    digest TEXT PRIMARY KEY
) WITHOUT ROWID, STRICT;

INSERT OR IGNORE INTO published_asset_digests(digest)
SELECT j.value FROM events AS e, json_each(e.event, '$.changes') AS c,
                  json_tree(c.value, '$.value') AS j
WHERE json_extract(c.value, '$.kind') IN ('document','page')
  AND j.key='asset' AND j.type='text';

INSERT OR IGNORE INTO published_asset_digests(digest)
SELECT j.value FROM objects AS o, json_tree(o.value) AS j
WHERE o.kind IN ('document','page') AND j.key='asset' AND j.type='text';

CREATE TRIGGER remember_new_public_assets AFTER INSERT ON objects
WHEN new.kind IN ('document','page')
BEGIN
    INSERT INTO published_asset_digests(digest)
    SELECT value FROM json_tree(new.value) WHERE key='asset' AND type='text'
    ON CONFLICT(digest) DO NOTHING;
END;

CREATE TRIGGER remember_updated_public_assets AFTER UPDATE OF value ON objects
WHEN new.kind IN ('document','page')
BEGIN
    INSERT INTO published_asset_digests(digest)
    SELECT value FROM json_tree(new.value) WHERE key='asset' AND type='text'
    ON CONFLICT(digest) DO NOTHING;
END;
