-- The packages each run's agent asked `serve` for the source of, and what came
-- of it.
CREATE TABLE run_packages (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    asked_at TEXT NOT NULL,
    -- As the agent gave them, or as the lockfile has them once it's found there.
    name TEXT NOT NULL,
    version TEXT,
    -- Set before the agent can read any of it, so NULL means it never could.
    checksum TEXT,
    -- Why it got nothing.
    error TEXT
);
CREATE INDEX run_packages_run ON run_packages (run_id);
