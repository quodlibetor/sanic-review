-- What each run's agent asked `serve` to check out, and what came of it.
CREATE TABLE run_checkouts (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    -- As the agent named it, or as GitHub does once it's looked up.
    repo TEXT NOT NULL,
    asked_at TEXT NOT NULL,
    -- Set before the agent can read any of it, so NULL means it never could.
    branch TEXT,
    commit_sha TEXT,
    -- Why it got nothing, or something older than it asked for.
    error TEXT
);
CREATE INDEX run_checkouts_run ON run_checkouts (run_id);
