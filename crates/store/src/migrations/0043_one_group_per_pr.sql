-- A PR is in at most one group, and a closed group's members are released:
-- their rows stay, marked `released`, as the group's history, and count
-- for nothing else. A closed group's name is free for a new one, so names
-- are unique among open groups only. SQLite can't drop the old UNIQUE on
-- `name_key`, so both tables are rebuilt, `pr_labels` first since it
-- references `labels`.
CREATE TABLE labels_new (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    name_key    TEXT NOT NULL,          -- lower(name), unique among open labels
    source      TEXT,
    created_at  TEXT NOT NULL,
    closed_at   TEXT,                   -- NULL while open
    closed_why  TEXT,                   -- 'done' (every member settled) or 'you'
    kind        TEXT NOT NULL DEFAULT 'review'
);
INSERT INTO labels_new (id, name, name_key, source, created_at, closed_at, closed_why, kind)
    SELECT id, name, name_key, source, created_at, closed_at, closed_why, kind FROM labels;
CREATE TEMP TABLE pr_labels_old AS SELECT * FROM pr_labels;
DROP TABLE pr_labels;
DROP TABLE labels;
ALTER TABLE labels_new RENAME TO labels;
CREATE UNIQUE INDEX labels_open_name ON labels (name_key) WHERE closed_at IS NULL;

CREATE TABLE pr_labels (
    label_id  INTEGER NOT NULL REFERENCES labels (id) ON DELETE CASCADE,
    repo      TEXT    NOT NULL,
    number    INTEGER NOT NULL,
    added_at  TEXT    NOT NULL,
    seq       INTEGER NOT NULL,         -- paste order, for the repo order on the page
    released  INTEGER NOT NULL DEFAULT 0, -- the label closed and let it go
    PRIMARY KEY (label_id, repo, number),
    FOREIGN KEY (repo, number) REFERENCES prs (repo, number)
);
INSERT INTO pr_labels (label_id, repo, number, added_at, seq, released)
    SELECT o.label_id, o.repo, o.number, o.added_at, o.seq, b.closed_at IS NOT NULL
    FROM pr_labels_old o JOIN labels b ON b.id = o.label_id;
DROP TABLE pr_labels_old;

-- A PR in several open groups keeps the one it joined last, or of those
-- joined at once the one created last.
DELETE FROM pr_labels
WHERE NOT released AND EXISTS (
    SELECT 1 FROM pr_labels o
    JOIN labels ob ON ob.id = o.label_id
    JOIN labels mb ON mb.id = pr_labels.label_id
    WHERE o.repo = pr_labels.repo AND o.number = pr_labels.number
          AND NOT o.released AND o.label_id != pr_labels.label_id
          AND (o.added_at, ob.created_at, ob.id) > (pr_labels.added_at, mb.created_at, mb.id)
);
CREATE INDEX pr_labels_pr ON pr_labels (repo, number);
CREATE UNIQUE INDEX pr_labels_one_group ON pr_labels (repo, number) WHERE NOT released;

-- A pin no open label of its kind holds any more ends.
UPDATE prs SET label_pinned_at = NULL
WHERE label_pinned_at IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM pr_labels m JOIN labels b ON b.id = m.label_id
    WHERE m.repo = prs.repo AND m.number = prs.number AND NOT m.released
          AND b.kind = 'review'
);
UPDATE prs SET mine_pinned_at = NULL
WHERE mine_pinned_at IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM pr_labels m JOIN labels b ON b.id = m.label_id
    WHERE m.repo = prs.repo AND m.number = prs.number AND NOT m.released
          AND b.kind = 'mine'
);
