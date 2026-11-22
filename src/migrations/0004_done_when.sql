-- Per-repo rule for when a task's work is done (D-13); NULL means unset.
ALTER TABLE repo ADD COLUMN done_when TEXT CHECK (done_when IN ('pushed', 'pr', 'merged'));
-- The commit a task's worktree was created from; NULL for tasks started before 0004.
ALTER TABLE task ADD COLUMN start_sha TEXT;
-- Latest automatic done check per task; a throttle cache, not history (events are history).
CREATE TABLE done_probe (
    task_id    INTEGER PRIMARY KEY REFERENCES task(id),
    checked_at TEXT NOT NULL,
    outcome    TEXT NOT NULL CHECK (outcome IN ('met', 'unmet', 'unknown')),
    detail     TEXT NOT NULL
);
