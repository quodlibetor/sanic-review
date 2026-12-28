-- What reaches `.claude` from beneath a PR, by the check of a head on a base
-- that found it: what its base branch has and the default branch doesn't, not
-- its own changes. Unlike those in `claude_holds` it holds only reviews of that
-- head on that base, and goes when they're checked again, since it may be on
-- the default branch by then. The columns are as there.
CREATE TABLE claude_beneath (
    repo      TEXT    NOT NULL,
    number    INTEGER NOT NULL,
    base_sha  TEXT    NOT NULL,
    head_sha  TEXT    NOT NULL,
    reason    TEXT    NOT NULL,
    path      TEXT    NOT NULL,
    link      TEXT    NOT NULL DEFAULT '',
    target    TEXT    NOT NULL DEFAULT '',
    PRIMARY KEY (repo, number, base_sha, head_sha, reason, path),
    FOREIGN KEY (repo, number) REFERENCES prs (repo, number)
);
