-- Whether the attempt was answered not found where nothing showed the
-- token could still see the PR: it settles the version asked for, as an
-- answered body does, without marking the comment deleted.
ALTER TABLE body_attempts ADD COLUMN not_found INTEGER NOT NULL DEFAULT 0;
