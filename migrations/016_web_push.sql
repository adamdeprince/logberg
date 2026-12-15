CREATE TABLE web_push_subscriptions (
    endpoint TEXT PRIMARY KEY,
    public_key BLOB NOT NULL,
    auth BLOB NOT NULL,
    language TEXT NOT NULL,
    delivered_sequence INTEGER NOT NULL,
    retry_at INTEGER NOT NULL DEFAULT 0
) STRICT, WITHOUT ROWID;

CREATE INDEX web_push_retry ON web_push_subscriptions(retry_at, endpoint);
