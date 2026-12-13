-- AgentFlow's own Push tag buttons say just "Push tag" (the owner, 2026-12-13: "lets also rename the
-- button to simply "push tag""); the tag is right above the button, and in its confirmation.
UPDATE actions SET label = 'Push tag' WHERE kind = 'tag' AND workdir = '' AND label LIKE 'Push tag %';
