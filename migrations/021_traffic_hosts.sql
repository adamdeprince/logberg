-- Keep every ordinal, including unsent keys referenced by open checkpoints.
-- Empty scope is the original single-site dictionary. 01 is the primary
-- of a multi-host installation. A published virtual host uses its UUID.
ALTER TABLE traffic_resource RENAME TO traffic_old;
CREATE TABLE traffic_resource (
    id INTEGER PRIMARY KEY CHECK(id > 0),
    uuid BLOB NOT NULL CHECK(length(uuid)=16),
    action TEXT NOT NULL CHECK(action IN ('page','document','original')),
    sent INTEGER NOT NULL DEFAULT 0,
    host BLOB NOT NULL DEFAULT X'' CHECK(host IN (X'',X'01') OR length(host)=16),
    UNIQUE(host,uuid,action)
) STRICT;
INSERT INTO traffic_resource(id,uuid,action,sent) SELECT id,uuid,action,sent FROM traffic_old;
DROP TABLE traffic_old;
CREATE TABLE traffic_totals (
    host BLOB NOT NULL,
    day INTEGER NOT NULL REFERENCES traffic_days(day),
    totals TEXT NOT NULL CHECK(json_valid(totals)),
    PRIMARY KEY(host,day)
) STRICT, WITHOUT ROWID;
INSERT INTO traffic_totals SELECT X'', day, totals FROM traffic_days WHERE totals IS NOT NULL;
