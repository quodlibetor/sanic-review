-- The commit of a PR's base that its diff was from; NULL for a default branch,
-- and for a PR from before this.
ALTER TABLE run_checkouts ADD COLUMN base_sha TEXT;
-- Whether `serve` checked it out because the run's session had it before,
-- rather than for the run's agent asking.
ALTER TABLE run_checkouts ADD COLUMN given_back INTEGER NOT NULL DEFAULT 0;
