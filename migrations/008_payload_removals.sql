CREATE TABLE audit_payload_removals (
    sequence BLOB NOT NULL REFERENCES audit_checkpoints(sequence),
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    PRIMARY KEY (kind, id, sequence)
) WITHOUT ROWID, STRICT;

-- Backfill the recorded visibility transitions from retained snapshot references.
CREATE VIEW audit_payload_removal_history AS
WITH snapshots AS (
    SELECT sequence, lag(sequence) OVER (ORDER BY sequence) AS previous
    FROM audit_payloads
)
SELECT snapshot.sequence, history.kind, history.id
FROM snapshots AS snapshot
JOIN audit_payload_dependencies AS history ON history.sequence=snapshot.previous
WHERE NOT EXISTS (
    SELECT 1 FROM audit_payload_dependencies AS latest
    WHERE latest.sequence=snapshot.sequence AND latest.kind=history.kind AND latest.id=history.id
);

INSERT INTO audit_payload_removals SELECT * FROM audit_payload_removal_history;
