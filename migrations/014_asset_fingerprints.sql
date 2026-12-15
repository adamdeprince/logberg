CREATE TABLE asset_fingerprints (
    digest TEXT PRIMARY KEY REFERENCES assets(digest) ON DELETE CASCADE,
    sha3_512 BLOB NOT NULL CHECK (length(sha3_512) = 64)
) WITHOUT ROWID, STRICT;

INSERT INTO asset_fingerprints(digest, sha3_512)
SELECT assets.digest, audit_payload_assets.sha3
FROM assets JOIN audit_payload_assets USING (digest)
WHERE length(assets.digest) = 64;
