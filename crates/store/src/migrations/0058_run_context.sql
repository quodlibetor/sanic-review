-- What a run's agent went without, beside what it was given and asked for.
-- Whether private repositories were left out of what it reached, for a review
-- that anyone may read; NULL for a run from before this was recorded.
ALTER TABLE runs ADD COLUMN reach_narrowed INTEGER;
-- Why its agent couldn't ask for repositories, if it was meant to be able to.
ALTER TABLE runs ADD COLUMN tools_error TEXT;
-- The repositories its profile names that were left out for that.
CREATE TABLE run_withheld (
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    repo TEXT NOT NULL,
    PRIMARY KEY (run_id, repo)
) WITHOUT ROWID;
