-- People, after the second review.

-- Who approved a token (01-1): the person who approved the request that made it, or rotated it
-- on the page. NULL: made before this migration, or on the server itself (the consultant's, the
-- CLI as root). Removing a person, or setting the admin up again, revokes what they approved.
ALTER TABLE tokens ADD COLUMN approved_by INTEGER REFERENCES people (id);
CREATE INDEX tokens_approved_by ON tokens (approved_by) WHERE approved_by IS NOT NULL;
-- Who approved or denied a request.
ALTER TABLE approvals ADD COLUMN decided_by INTEGER REFERENCES people (id);
-- Who made a setup code: the token it's traded for is theirs to answer for.
ALTER TABLE setup_codes ADD COLUMN made_by INTEGER REFERENCES people (id);

-- Every username a person ever had (01-3, 01-7). Authors are kept as text, so a name that was
-- someone's stays theirs: nobody else and no project can take it, renamed or removed. Names from
-- before this migration are only known as far as people still have them.
CREATE TABLE people_names (
    name      TEXT PRIMARY KEY COLLATE NOCASE,
    person_id INTEGER NOT NULL REFERENCES people (id)
);
INSERT INTO people_names (name, person_id) SELECT username, id FROM people WHERE username IS NOT NULL;
