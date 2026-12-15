CREATE TABLE audit_payloads (
    sequence BLOB PRIMARY KEY REFERENCES audit_checkpoints(sequence),
    canonical BLOB,
    signature BLOB CHECK (length(signature)=4627),
    withdrawn INTEGER NOT NULL DEFAULT 0 CHECK (withdrawn IN (0,1)),
    CHECK ((canonical IS NULL) = (signature IS NULL))
) WITHOUT ROWID, STRICT;

CREATE TRIGGER immutable_payload_commitment BEFORE UPDATE OF canonical,signature ON audit_payloads
WHEN old.canonical IS NOT NULL
BEGIN SELECT RAISE(ABORT,'Site payload commitments are immutable'); END;

CREATE TABLE audit_payload_chunks (
    digest BLOB PRIMARY KEY CHECK (length(digest)=64),
    data BLOB NOT NULL
) WITHOUT ROWID, STRICT;

CREATE TABLE audit_payload_parts (
    sequence BLOB NOT NULL REFERENCES audit_payloads(sequence),
    ordinal INTEGER NOT NULL,
    digest BLOB NOT NULL REFERENCES audit_payload_chunks(digest),
    PRIMARY KEY(sequence, ordinal)
) WITHOUT ROWID, STRICT;

CREATE TABLE audit_payload_dependencies (
    sequence BLOB NOT NULL REFERENCES audit_payloads(sequence),
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    PRIMARY KEY(sequence, kind, id)
) WITHOUT ROWID, STRICT;

CREATE INDEX payloads_by_dependency ON audit_payload_dependencies(kind,id,sequence);

CREATE TABLE audit_payload_assets (
    digest TEXT PRIMARY KEY,
    length INTEGER NOT NULL CHECK (length >= 0),
    sha3 BLOB NOT NULL CHECK (length(sha3)=64)
) WITHOUT ROWID, STRICT;

CREATE TABLE audit_payload_asset_refs (
    sequence BLOB NOT NULL REFERENCES audit_payloads(sequence),
    digest TEXT NOT NULL REFERENCES audit_payload_assets(digest),
    PRIMARY KEY(sequence, digest)
) WITHOUT ROWID, STRICT;
