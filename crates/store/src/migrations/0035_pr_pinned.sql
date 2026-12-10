-- When a PR was added by its URL, which keeps it polled and listed until
-- it's unpinned; NULL when it isn't pinned.
ALTER TABLE prs ADD COLUMN pinned_at TEXT;
