-- Whether a queued review's head has to be sent for its `.claude` check again,
-- since its PR's base changed, or whether you trust that did. `serve` clears it
-- as it sends it.
ALTER TABLE runs ADD COLUMN recheck INTEGER NOT NULL DEFAULT 0;
-- What the warning showed you of `.claude` when you started the review, as JSON
-- (`Shown`): what holds it beyond that keeps it from starting. NULL if it was
-- never started.
ALTER TABLE runs ADD COLUMN started_past TEXT;
-- The same for what `sanic-review review` asks for. NULL is nothing shown.
ALTER TABLE start_requests ADD COLUMN shown TEXT;
