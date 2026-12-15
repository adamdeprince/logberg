CREATE TABLE audit_identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    municipality BLOB NOT NULL CHECK (length(municipality)=16),
    chain BLOB NOT NULL CHECK (length(chain)=16),
    key_id BLOB NOT NULL CHECK (length(key_id)=64),
    public_key BLOB NOT NULL CHECK (length(public_key)=2592)
) STRICT;

CREATE TABLE audit_events (
    sequence BLOB PRIMARY KEY CHECK (length(sequence)=8),
    event_id BLOB UNIQUE NOT NULL CHECK (length(event_id)=16),
    canonical BLOB NOT NULL,
    digest BLOB NOT NULL CHECK (length(digest)=64),
    revision INTEGER NOT NULL
) WITHOUT ROWID, STRICT;

CREATE TABLE audit_checkpoints (
    sequence BLOB PRIMARY KEY REFERENCES audit_events(sequence),
    canonical BLOB NOT NULL,
    signature BLOB NOT NULL CHECK (length(signature)=4627)
) WITHOUT ROWID, STRICT;

CREATE TABLE audit_manifests (
    sequence BLOB PRIMARY KEY REFERENCES audit_events(sequence),
    document TEXT NOT NULL,
    revision INTEGER NOT NULL,
    canonical BLOB NOT NULL,
    signature BLOB NOT NULL CHECK (length(signature)=4627)
) WITHOUT ROWID, STRICT;

CREATE INDEX audit_manifest_by_version ON audit_manifests(document, revision);

CREATE TRIGGER audit_event_no_update BEFORE UPDATE ON audit_events BEGIN SELECT RAISE(ABORT,'Audit events are immutable'); END;
CREATE TRIGGER audit_event_no_delete BEFORE DELETE ON audit_events BEGIN SELECT RAISE(ABORT,'Audit events are immutable'); END;
CREATE TRIGGER audit_checkpoint_no_update BEFORE UPDATE ON audit_checkpoints BEGIN SELECT RAISE(ABORT,'Audit checkpoints are immutable'); END;
CREATE TRIGGER audit_checkpoint_no_delete BEFORE DELETE ON audit_checkpoints BEGIN SELECT RAISE(ABORT,'Audit checkpoints are immutable'); END;
CREATE TRIGGER audit_manifest_no_update BEFORE UPDATE ON audit_manifests BEGIN SELECT RAISE(ABORT,'Audit manifests are immutable'); END;
CREATE TRIGGER audit_manifest_no_delete BEFORE DELETE ON audit_manifests BEGIN SELECT RAISE(ABORT,'Audit manifests are immutable'); END;
CREATE TRIGGER audit_identity_no_update BEFORE UPDATE ON audit_identity BEGIN SELECT RAISE(ABORT,'The audit identity is immutable'); END;
CREATE TRIGGER audit_identity_no_delete BEFORE DELETE ON audit_identity BEGIN SELECT RAISE(ABORT,'The audit identity is immutable'); END;
