CREATE TABLE publication_files (
    name TEXT NOT NULL,
    position INTEGER NOT NULL,
    fragment TEXT NOT NULL,
    PRIMARY KEY (name, position)
) WITHOUT ROWID, STRICT;

CREATE TABLE public_history (
    sequence INTEGER NOT NULL,
    kind TEXT NOT NULL,
    id TEXT NOT NULL,
    action TEXT NOT NULL,
    published_at TEXT NOT NULL,
    author TEXT NOT NULL,
    approver TEXT NOT NULL,
    PRIMARY KEY (sequence, kind, id)
) WITHOUT ROWID, STRICT;

-- Project only committed public objects. Replication events also contain private data.
CREATE VIEW public_history_projection AS
SELECT e.seq,
       json_extract(change.value, '$.kind') AS kind,
       json_extract(change.value, '$.id') AS id,
       CASE json_extract(change.value, '$.op') WHEN 'put' THEN 'Published' ELSE 'Removed' END,
       json_extract(e.event, '$.time'),
       COALESCE((SELECT json_extract(d.value, '$.value.public_author')
                 FROM json_each(e.event, '$.changes') d
                 WHERE json_extract(d.value, '$.kind') = 'draft'
                   AND json_extract(d.value, '$.value.status') = 'approved'
                   AND json_type(d.value, '$.value.public_author') = 'text'), ''),
       COALESCE((SELECT json_extract(d.value, '$.value.public_approver')
                 FROM json_each(e.event, '$.changes') d
                 WHERE json_extract(d.value, '$.kind') = 'draft'
                   AND json_extract(d.value, '$.value.status') = 'approved'
                   AND json_type(d.value, '$.value.public_approver') = 'text'), '')
FROM events e, json_each(e.event, '$.changes') change
WHERE json_extract(change.value, '$.kind') IN ('settings', 'page', 'document', 'record', 'ordinance_item')
  AND json_extract(change.value, '$.op') IN ('put', 'delete')
  AND json_type(change.value, '$.id') = 'text';

INSERT INTO public_history SELECT * FROM public_history_projection;

CREATE TRIGGER public_history_record AFTER INSERT ON events
BEGIN
    INSERT INTO public_history SELECT * FROM public_history_projection WHERE seq = new.seq;
END;
