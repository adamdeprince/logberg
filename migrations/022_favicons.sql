-- Retain the same withdrawal protections as other published images.
CREATE TRIGGER remember_new_favicon AFTER INSERT ON objects
WHEN new.kind IN ('settings','virtual_host') AND json_type(new.value,'$.favicon.asset')='text'
BEGIN
    INSERT INTO published_asset_digests(digest) VALUES(json_extract(new.value,'$.favicon.asset'))
    ON CONFLICT(digest) DO NOTHING;
END;
CREATE TRIGGER remember_updated_favicon AFTER UPDATE OF value ON objects
WHEN new.kind IN ('settings','virtual_host') AND json_type(new.value,'$.favicon.asset')='text'
BEGIN
    INSERT INTO published_asset_digests(digest) VALUES(json_extract(new.value,'$.favicon.asset'))
    ON CONFLICT(digest) DO NOTHING;
END;
