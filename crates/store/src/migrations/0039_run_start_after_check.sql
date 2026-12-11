-- Whether Review all left queued the run: it starts once its head's
-- `.claude` check finds nothing, whatever manual reviews say.
ALTER TABLE runs ADD COLUMN start_after_check INTEGER NOT NULL DEFAULT 0;
-- When a refresh last found that no profile covers the PR, cleared by the
-- next snapshot; it tells "no profile" from "over the cap" on a group's page.
ALTER TABLE prs ADD COLUMN uncovered_at TEXT;
