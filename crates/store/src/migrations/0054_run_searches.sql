-- What each run's agent searched GitHub's code for, and what came of it.
CREATE TABLE run_searches (
    id INTEGER PRIMARY KEY,
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    asked_at TEXT NOT NULL,
    -- As the agent gave them, checked or not; repo is NULL for a search of all
    -- it reaches.
    query TEXT NOT NULL,
    repo TEXT,
    path TEXT,
    extension TEXT,
    language TEXT,
    page INTEGER NOT NULL,
    -- How many results it was given, and how many GitHub gave that it may not
    -- have, which it isn't told.
    given INTEGER NOT NULL DEFAULT 0,
    dropped INTEGER NOT NULL DEFAULT 0,
    -- Why it got nothing.
    error TEXT
);
CREATE INDEX run_searches_run ON run_searches (run_id);
-- The repositories, besides the PR's own, that a search gave the agent text
-- of. Set before it gets any.
CREATE TABLE run_search_repos (
    search_id INTEGER NOT NULL REFERENCES run_searches (id) ON DELETE CASCADE,
    repo TEXT NOT NULL,
    PRIMARY KEY (search_id, repo)
) WITHOUT ROWID;
