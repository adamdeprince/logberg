-- Rebuild older projections, which indexed fallback content in every locale.
INSERT OR IGNORE INTO search_dirty(kind, id) VALUES ('settings', 'site');
