-- Whether the checkout is whole. Its commit is recorded before any of it is
-- there to read, and git can fail after that: the session then may have read
-- some of it, and never had it. What's there already is taken to be whole.
ALTER TABLE run_checkouts ADD COLUMN landed INTEGER NOT NULL DEFAULT 0;
UPDATE run_checkouts SET landed = 1 WHERE commit_sha IS NOT NULL;
