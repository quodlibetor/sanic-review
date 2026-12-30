-- What the checks the PR's base requires say (`RequiredChecks`). NULL when
-- none is required, or it isn't known or wasn't asked which are, as for every
-- PR until it's next polled: then all its checks count.
ALTER TABLE prs ADD COLUMN required_checks TEXT;
