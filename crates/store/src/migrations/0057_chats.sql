-- The chats that agents' tools were opened for, which `serve` goes by to say
-- what one may ask for, and until when.
CREATE TABLE chats (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    -- The run whose session it goes on in, and the one whose worktree that
    -- uses: only one chat has that at a time.
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    worktree_run INTEGER NOT NULL,
    opened_at TEXT NOT NULL,
    allow_edits INTEGER NOT NULL,
    -- Whether it's for a command that was printed, which nothing sees end.
    printed INTEGER NOT NULL,
    closed_at TEXT
);
CREATE INDEX chats_run ON chats (run_id);
CREATE UNIQUE INDEX chats_open ON chats (worktree_run) WHERE closed_at IS NULL;
-- The chat that asked, on its run's record; NULL for the run's own agent.
ALTER TABLE run_checkouts ADD COLUMN chat INTEGER REFERENCES chats (id) ON DELETE CASCADE;
ALTER TABLE run_searches ADD COLUMN chat INTEGER REFERENCES chats (id) ON DELETE CASCADE;
