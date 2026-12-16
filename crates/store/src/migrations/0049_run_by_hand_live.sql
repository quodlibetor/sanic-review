-- Whether `by_hand` was set by the `serve` running now, which sends such a
-- run straight to its worker. One left from an earlier `serve` goes back
-- through the holds when the next one starts, as an automatic run does,
-- so `recover_runs` clears this.
ALTER TABLE runs ADD COLUMN by_hand_live INTEGER NOT NULL DEFAULT 0;
