-- How a refresh last found the PR not open; NULL while open or not known to be closed.
ALTER TABLE prs ADD COLUMN closed_as TEXT CHECK (closed_as IN ('merged', 'closed', 'gone'));
