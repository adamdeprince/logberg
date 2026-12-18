-- Ordinals are append-only. Blocks refer to the dictionary prefix at capture.
CREATE TABLE traffic_resource (
    id INTEGER PRIMARY KEY CHECK(id > 0),
    uuid BLOB NOT NULL CHECK(length(uuid)=16),
    action TEXT NOT NULL CHECK(action IN ('page','document','original')),
    sent INTEGER NOT NULL DEFAULT 0,
    UNIQUE(uuid, action)
) STRICT;
CREATE TABLE traffic_days (
    day INTEGER PRIMARY KEY,
    resources INTEGER NOT NULL,
    compressed INTEGER NOT NULL,
    counts BLOB NOT NULL,
    totals TEXT CHECK(totals IS NULL OR json_valid(totals)),
    witness BLOB
) STRICT;
CREATE TABLE traffic_dirty (hour INTEGER PRIMARY KEY) STRICT;
CREATE INDEX traffic_open ON traffic_days(day) WHERE totals IS NULL;
