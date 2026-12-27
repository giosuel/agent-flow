-- A usage reset the owner uses during the week (2026-12-27: "agentflow shows the wrong usage
-- numbers since I manually used a reset this week"): the week goes back to 0% and still ends when
-- it did, so only a lower % from a newer reply tells it from an idle session's old number.
-- When the session that sent a sample had its last reply; NULL from a flow that doesn't say.
ALTER TABLE plan_samples ADD COLUMN replied_at BIGINT;
-- Each such reset: when, the end of the week it was in, and the % used just before it.
CREATE TABLE plan_resets (
    at BIGINT NOT NULL,
    week_reset BIGINT NOT NULL,
    used DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (at)
);
