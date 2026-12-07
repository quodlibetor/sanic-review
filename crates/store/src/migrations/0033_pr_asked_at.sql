-- When a request to you that wasn't withdrawn was last made, from the PR's
-- timeline; NULL until the PR's next poll, and when there's none.
ALTER TABLE prs ADD COLUMN asked_at TEXT;
