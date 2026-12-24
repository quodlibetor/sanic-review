-- The default branches agents read beside a PR: each repository's, as last
-- looked at, and what every run was given.
CREATE TABLE reference_repos (
    repo TEXT PRIMARY KEY,
    -- NULL until a look succeeds.
    branch TEXT,
    commit_sha TEXT,
    looked_at TEXT,
    -- Why the latest look failed; NULL when it succeeded.
    error TEXT
);
CREATE TABLE run_references (
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    repo TEXT NOT NULL,
    -- NULL when the run couldn't be given it.
    branch TEXT,
    commit_sha TEXT,
    looked_at TEXT,
    -- Why it was older than the run, or missing.
    error TEXT,
    PRIMARY KEY (run_id, repo)
);
-- The `read_paths` the run was given, as a JSON array; NULL when nothing was
-- recorded, as for a run from before this.
ALTER TABLE runs ADD COLUMN read_paths TEXT;
