-- When others could first see a comment, by GitHub's publishedAt: one in a
-- review is drafted, at created_at, before the review is submitted. NULL,
-- with created_at standing in, for one stored before this until a poll lists
-- it again, and for yours in a review you haven't submitted.
ALTER TABLE comments ADD COLUMN published_at TEXT;
