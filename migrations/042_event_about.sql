-- An event can point at what it is about when that isn't a record (A20.16): "handbook:OWNER.md@42",
-- a handbook revision, whose changed sections the news shows.
ALTER TABLE events ADD COLUMN about TEXT;
