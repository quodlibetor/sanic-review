-- What a label groups: 'review', others' PRs you review, or 'mine', your
-- own PRs. Set when the label is created; labels from before are 'review'.
ALTER TABLE labels ADD COLUMN kind TEXT NOT NULL DEFAULT 'review';
-- When a 'mine' label pinned your PR, which keeps it polled and listed
-- until it's found merged or closed; NULL when it isn't. Set only where
-- MAX_MINE_PINNED is checked.
ALTER TABLE prs ADD COLUMN mine_pinned_at TEXT;
