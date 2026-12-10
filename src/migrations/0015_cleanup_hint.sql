-- Latest offline cleanup-eligibility check per closed task (D-25); a throttle cache for
-- `sr task list` and `sr ui`, not history.
CREATE TABLE cleanup_hint (
    task_id    INTEGER PRIMARY KEY REFERENCES task(id),
    checked_at TEXT NOT NULL,
    eligible   INTEGER NOT NULL CHECK (eligible IN (0, 1)),
    why        TEXT NOT NULL
);
