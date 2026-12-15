CREATE INDEX draft_uploads_by_draft ON objects(json_extract(value, '$.draft')) WHERE kind='draft_asset';
CREATE INDEX retained_metadata_by_draft ON objects(json_extract(value, '$.draft'), revision) WHERE kind='draft_history';
CREATE TABLE discarded_draft_uploads (
    digest TEXT PRIMARY KEY
) WITHOUT ROWID, STRICT;
