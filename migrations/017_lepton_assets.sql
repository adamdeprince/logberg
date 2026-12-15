ALTER TABLE assets ADD COLUMN jpeg_storage TEXT NOT NULL DEFAULT 'pending'
    CHECK (jpeg_storage IN ('pending', 'raw', 'lepton'));
ALTER TABLE assets ADD COLUMN jpeg_original_size INTEGER
    CHECK ((jpeg_storage = 'lepton' AND jpeg_original_size > 0 AND mime = 'image/jpeg')
        OR (jpeg_storage <> 'lepton' AND jpeg_original_size IS NULL));

CREATE INDEX assets_pending_jpeg ON assets(digest)
    WHERE mime = 'image/jpeg' AND jpeg_storage = 'pending';
