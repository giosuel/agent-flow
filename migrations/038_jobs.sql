-- A job that's over here (cancelled, given up on) while its unit may still run on its builder,
-- which couldn't be reached to stop it: the scheduler stops it there once the builder answers
-- again, and the job keeps its slot until then.
ALTER TABLE remote_jobs ADD COLUMN stop_pending INTEGER NOT NULL DEFAULT 0;

-- The owner paused builds on a builder: kept, so an AgentFlow restart doesn't resume them.
ALTER TABLE build_servers ADD COLUMN paused INTEGER NOT NULL DEFAULT 0;
