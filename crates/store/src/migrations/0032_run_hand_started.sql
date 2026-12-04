-- Whether you ever started a review of this run's PR by hand.
-- Unlike `by_hand`, which the next automatic queueing of the same head
-- resets, it only ever goes on, so the PR stays out of `other_authors`'s
-- list-only rule.
ALTER TABLE runs ADD COLUMN hand_started INTEGER NOT NULL DEFAULT 0;
UPDATE runs SET hand_started = by_hand;
