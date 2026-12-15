CREATE INDEX object_edits ON objects (json_extract(value, '$.draft'))
    WHERE kind = 'edit';

CREATE INDEX object_documents_by_date ON objects (json_extract(value, '$.date'))
    WHERE kind = 'document';
