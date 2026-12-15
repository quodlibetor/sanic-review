-- When the head branch last changed, in UTC: its head commit's date or a
-- later force push. NULL until the PR's next poll, and when GitHub didn't say.
ALTER TABLE prs ADD COLUMN last_push TEXT;
