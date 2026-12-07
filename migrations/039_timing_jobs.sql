-- A job is its own timing (the owner, 2026-12-07: "i think we can just use the job here, no? we
-- only time the jobs anyways"): its row in Timings names the job and links to it, and a job says
-- what it's on when it's started (flow remote --on, or the --on of the flow time around it).
ALTER TABLE timings ADD COLUMN job_id INTEGER REFERENCES remote_jobs (id);
ALTER TABLE remote_jobs ADD COLUMN on_record INTEGER REFERENCES records (id);
ALTER TABLE remote_jobs ADD COLUMN on_milestone INTEGER REFERENCES milestones (id);
-- The timings jobs logged so far: the one finished at that moment on that builder.
UPDATE timings SET job_id = (
    SELECT j.id FROM remote_jobs j
    WHERE j.project_id = timings.project_id AND j.server = timings.place AND j.finished_at IS NOT NULL
      AND abs(j.finished_at - timings.at) < 2000
    ORDER BY abs(j.finished_at - timings.at) LIMIT 1)
WHERE actor = 'agentflow';
