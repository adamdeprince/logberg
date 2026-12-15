CREATE INDEX virtual_host_name ON objects(json_extract(value,'$.hostname')) WHERE kind='virtual_host';

-- Include individual host publications in the same projection as pages and settings.
DROP VIEW public_history_projection;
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
WHERE json_extract(change.value, '$.kind') IN ('settings', 'page', 'document', 'record', 'ordinance_item', 'virtual_host')
  AND json_extract(change.value, '$.op') IN ('put', 'delete')
  AND json_type(change.value, '$.id') = 'text';
