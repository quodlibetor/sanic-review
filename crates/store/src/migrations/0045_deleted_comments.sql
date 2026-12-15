-- When a poll that GitHub answered whole no longer listed the comment, or
-- the review thread: it was deleted on GitHub. NULL while it's listed, and
-- cleared if a later poll lists it again.
ALTER TABLE comments ADD COLUMN deleted_at TEXT;
ALTER TABLE threads ADD COLUMN deleted_at TEXT;
-- Marking a thread's deleted comments, and `threads()`, read comments by
-- thread.
CREATE INDEX comments_thread ON comments (repo, number, thread_id);
