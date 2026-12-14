-- PRs `sanic-review labels add` asked the running `serve` to add to a
-- group, through intake. serve marks each taken as it starts on it and
-- answers it; the command reads the answer and deletes the row. One serve
-- never took is withdrawn by the command that made it.
CREATE TABLE group_requests (
    id            INTEGER PRIMARY KEY,
    repo          TEXT    NOT NULL,
    number        INTEGER NOT NULL,
    label         TEXT    NOT NULL,   -- the group's name, as typed
    requested_at  TEXT    NOT NULL,
    taken_at      TEXT,               -- when serve took it; NULL until then
    answered_at   TEXT,
    added         INTEGER,            -- whether the PR joined the group
    answer        TEXT                -- what came of it, in words
);
