-- Pull requests and tags, after the second review.

-- Each tag is kept with its repository: a project that moved to another repository lists only the
-- new one's tags, not the old one's under the new name (03-4).
ALTER TABLE repo_tags ADD COLUMN repo TEXT NOT NULL DEFAULT '';
UPDATE repo_tags SET repo = coalesce((SELECT trim(p.repo) FROM projects p WHERE p.id = repo_tags.project_id), '');

-- Merge buttons from before PRs were merged on GitHub (D-294) were withdrawn only when their PR
-- synced again, which a paused or archived project's never do: all of them now (03-2).
UPDATE actions SET state = 'withdrawn' WHERE kind = 'merge' AND state IN ('waiting', 'failed', 'running');
