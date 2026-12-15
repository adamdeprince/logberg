-- Drop retired banner action labels from search while retaining reusable vectors.
INSERT OR IGNORE INTO search_dirty(kind, id) VALUES ('settings', 'site');
