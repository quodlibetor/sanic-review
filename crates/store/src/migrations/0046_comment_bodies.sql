-- GitHub's lastEditedAt as the last snapshot saw it; NULL if never edited.
ALTER TABLE comments ADD COLUMN edited_at TEXT;
-- The version of `body` held, as GitHub sent it: its lastEditedAt, or
-- created_at if it had none. NULL until a body arrives.
ALTER TABLE comments ADD COLUMN body_at TEXT;
-- The version the last body fetch asked for, how many answered attempts
-- there have been at it, and when the next may go.
ALTER TABLE comments ADD COLUMN body_tried TEXT;
ALTER TABLE comments ADD COLUMN body_tries INTEGER NOT NULL DEFAULT 0;
ALTER TABLE comments ADD COLUMN body_retry_at TEXT;
-- When a hunk fetch for the thread was answered, whatever it returned;
-- and how many have failed since, and when the next may go.
ALTER TABLE threads ADD COLUMN hunk_at TEXT;
ALTER TABLE threads ADD COLUMN hunk_tries INTEGER NOT NULL DEFAULT 0;
ALTER TABLE threads ADD COLUMN hunk_retry_at TEXT;
-- Bodies stored before were fetched in full.
UPDATE comments SET body_at = created_at;
-- Whether the PR's comments have edit times: a full snapshot since this
-- migration wrote them. Until one has, a snapshot without bodies leaves
-- them alone, since a comment edited before this migration would read
-- as old. A PR first stored after it has none to get wrong.
ALTER TABLE prs ADD COLUMN edits_known INTEGER NOT NULL DEFAULT 1;
UPDATE prs SET edits_known = 0;
-- Each answered attempt at a comment's body since its body was last
-- current: the version asked for, and GitHub's message if it failed
-- (NULL for a body). A wait counts the attempts after the highest id when
-- it began, which AUTOINCREMENT keeps from being reused.
CREATE TABLE body_attempts (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    comment_id TEXT NOT NULL REFERENCES comments (id),
    want       TEXT NOT NULL,
    error      TEXT
);
CREATE INDEX body_attempts_comment ON body_attempts (comment_id);
