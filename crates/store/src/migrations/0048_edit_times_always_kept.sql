-- A summary now records every comment's edit time, so a comment edited
-- before edit times were kept reads as old once and is fetched again,
-- rather than its edits going unseen until a full snapshot.
ALTER TABLE prs DROP COLUMN edits_known;
