-- login_links gets an id of its own (M25.3): it was keyed by its hash, and the pages named a link
-- by SQLite's rowid, which other databases don't have. Every link keeps its number.
CREATE TABLE login_links_new (
    id         INTEGER PRIMARY KEY,
    hash       BLOB NOT NULL UNIQUE,
    purpose    TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_at    INTEGER,
    person_id  INTEGER REFERENCES people (id),
    made_by    INTEGER REFERENCES people (id)
);
INSERT INTO login_links_new (id, hash, purpose, created_at, expires_at, used_at, person_id, made_by)
    SELECT rowid, hash, purpose, created_at, expires_at, used_at, person_id, made_by FROM login_links;
DROP TABLE login_links;
ALTER TABLE login_links_new RENAME TO login_links;
