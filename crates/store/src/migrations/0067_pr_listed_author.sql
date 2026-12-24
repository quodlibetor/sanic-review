-- Whether `auto_review_authors` let the PR's author through as of its last
-- refresh, which makes it a review you owe whether or not you're asked.
ALTER TABLE prs ADD COLUMN listed_author INTEGER NOT NULL DEFAULT 0;
