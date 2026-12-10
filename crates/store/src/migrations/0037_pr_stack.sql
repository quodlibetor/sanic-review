-- GitHub's stack the PR is in, as last polled: its number in the repo, the
-- PR's position (1 nearest the base) and the stack's size; NULL when none.
ALTER TABLE prs ADD COLUMN stack_number INTEGER;
ALTER TABLE prs ADD COLUMN stack_position INTEGER;
ALTER TABLE prs ADD COLUMN stack_size INTEGER;
