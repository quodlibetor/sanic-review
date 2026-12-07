-- The head and base branch names and the commit count, for the PR page's
-- header; NULL until the PR's next poll, and when GitHub didn't say.
ALTER TABLE prs ADD COLUMN head_ref TEXT;
ALTER TABLE prs ADD COLUMN base_ref TEXT;
ALTER TABLE prs ADD COLUMN commits INTEGER;
