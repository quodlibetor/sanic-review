-- The PR whose head an agent asked for; NULL for a default branch. `branch` is
-- then the one the PR is to be merged into.
ALTER TABLE run_checkouts ADD COLUMN pr INTEGER;
