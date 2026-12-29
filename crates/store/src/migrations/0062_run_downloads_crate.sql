-- The package from crates.io that a run waited for, and its version; NULL for
-- something from GitHub. `repo` is then ''.
ALTER TABLE run_downloads ADD COLUMN crate TEXT;
ALTER TABLE run_downloads ADD COLUMN version TEXT;
