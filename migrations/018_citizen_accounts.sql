CREATE UNIQUE INDEX citizen_email_link ON objects(json_extract(value,'$.challenge.id'))
    WHERE kind='citizen' AND json_type(value,'$.challenge.id')='text';
CREATE INDEX transcript_suggestions_by_citizen ON objects(json_extract(value,'$.citizen'),revision)
    WHERE kind='transcript_suggestion';
