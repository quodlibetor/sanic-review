-- A PR stored from its brief (scalars, reviews, stack place), not a full
-- snapshot: a closed PR intake added. `Store::known` has no baseline for it
-- until a full write, which clears this.
ALTER TABLE prs ADD COLUMN partial INTEGER NOT NULL DEFAULT 0;
