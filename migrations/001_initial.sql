CREATE TABLE objects (
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    value TEXT NOT NULL CHECK (json_valid(value)),
    revision INTEGER NOT NULL,
    PRIMARY KEY (kind, id)
) WITHOUT ROWID;

CREATE TABLE events (
    seq INTEGER PRIMARY KEY,
    term INTEGER NOT NULL,
    event TEXT NOT NULL CHECK (json_valid(event))
) STRICT;

CREATE TABLE local (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE assets (
    digest TEXT NOT NULL UNIQUE,
    mime TEXT NOT NULL,
    data BLOB NOT NULL
) STRICT;
