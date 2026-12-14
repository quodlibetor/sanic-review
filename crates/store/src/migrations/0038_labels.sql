-- Local groups of PRs. A PR can carry several labels.
CREATE TABLE labels (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    name_key    TEXT NOT NULL UNIQUE,   -- lower(name), for uniqueness ignoring case
    source      TEXT,                   -- "Wentan's Slack post": the suggestion it came from
    created_at  TEXT NOT NULL,
    closed_at   TEXT,                   -- NULL while open
    closed_why  TEXT                    -- 'done' (every member settled) or 'you'
);
CREATE TABLE pr_labels (
    label_id  INTEGER NOT NULL REFERENCES labels (id) ON DELETE CASCADE,
    repo      TEXT    NOT NULL,
    number    INTEGER NOT NULL,
    added_at  TEXT    NOT NULL,
    seq       INTEGER NOT NULL,         -- paste order, for the repo order on the page
    PRIMARY KEY (label_id, repo, number),
    FOREIGN KEY (repo, number) REFERENCES prs (repo, number)
);
CREATE INDEX pr_labels_pr ON pr_labels (repo, number);
-- When a label pinned the PR, which keeps it polled and listed; NULL when
-- it isn't. Set only where MAX_LABEL_PINNED is checked.
ALTER TABLE prs ADD COLUMN label_pinned_at TEXT;
