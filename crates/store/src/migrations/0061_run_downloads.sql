-- What a run waited for from GitHub, in order, for its log once `serve` no
-- longer has that in memory. Replaced when the run runs again.
CREATE TABLE run_downloads (
    run_id    INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    seq       INTEGER NOT NULL,
    repo      TEXT    NOT NULL,
    -- The PR whose head it was, or NULL for the default branch.
    pull      INTEGER,
    -- Whether its agent asked for it.
    asked     INTEGER NOT NULL,
    -- 'had', 'without', 'older' (without the latest) or 'over' (the run ended
    -- first), and why it went without.
    got       TEXT    NOT NULL,
    why       TEXT,
    -- Its download, if there was one: why it failed, the bytes received, how
    -- long it took, and how many attempts it needed. Without any there was none.
    failed    TEXT,
    received  INTEGER,
    seconds   INTEGER NOT NULL DEFAULT 0,
    attempts  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (run_id, seq)
);
