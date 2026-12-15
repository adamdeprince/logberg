-- Derived operational state. Weather polling never writes municipal events.
CREATE TABLE weather_cache (
    zip TEXT PRIMARY KEY,
    next_attempt INTEGER NOT NULL,
    grid TEXT CHECK(grid IS NULL OR json_valid(grid)),
    etag TEXT,
    report TEXT CHECK(report IS NULL OR json_valid(report)),
    checked_at INTEGER
) WITHOUT ROWID, STRICT;

CREATE INDEX weather_page_publications ON public_history(sequence) WHERE kind='page';

CREATE TRIGGER remember_new_emergency_assets AFTER INSERT ON objects
WHEN new.kind='settings' AND new.id='site' AND json_extract(new.value,'$.emergency.active')=1
BEGIN
    INSERT INTO published_asset_digests(digest)
    SELECT json_extract(value,'$.asset') FROM json_each(new.value,'$.emergency.images')
    WHERE json_type(value,'$.asset')='text'
    ON CONFLICT(digest) DO NOTHING;
END;

CREATE TRIGGER remember_updated_emergency_assets AFTER UPDATE OF value ON objects
WHEN new.kind='settings' AND new.id='site' AND json_extract(new.value,'$.emergency.active')=1
BEGIN
    INSERT INTO published_asset_digests(digest)
    SELECT json_extract(value,'$.asset') FROM json_each(new.value,'$.emergency.images')
    WHERE json_type(value,'$.asset')='text'
    ON CONFLICT(digest) DO NOTHING;
END;
