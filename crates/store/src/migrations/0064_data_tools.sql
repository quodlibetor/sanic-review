-- The names of the data tools a run's session was given, a chat with it
-- included, as a JSON array; NULL for none.
ALTER TABLE runs ADD COLUMN data_tools TEXT;
-- What agents called those with, and what came of it. Never what they answered.
CREATE TABLE run_data_calls (
    -- Never one that another call had: what a call's command said is kept by it.
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id INTEGER NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    -- The chat that asked; NULL for the run's own agent.
    chat INTEGER REFERENCES chats (id) ON DELETE CASCADE,
    asked_at TEXT NOT NULL,
    tool TEXT NOT NULL,
    -- As the agent gave them, as JSON.
    arguments TEXT NOT NULL,
    -- Why it got no output; NULL if it did.
    error TEXT
);
CREATE INDEX run_data_calls_run ON run_data_calls (run_id);
