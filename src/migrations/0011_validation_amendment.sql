-- VALIDATION-only plan amendments and suspect-step flags (D-22).

-- The approved revision a revision amends; NULL for planner and builder revisions. The existing
-- plan_no_update trigger keeps it fixed.
ALTER TABLE plan ADD COLUMN amends INTEGER REFERENCES plan(id);

-- A builder's or reviewer's report that a VALIDATION step looks wrong; not an attempt event, and
-- `plan_id` is the revision in force when it was raised.
CREATE TABLE step_suspect (
    id         INTEGER PRIMARY KEY,
    task_id    INTEGER NOT NULL REFERENCES task(id),
    plan_id    INTEGER NOT NULL REFERENCES plan(id),
    attempt_id INTEGER NOT NULL REFERENCES attempt(id),
    step       INTEGER NOT NULL CHECK (step > 0),
    evidence   TEXT NOT NULL,
    event_id   INTEGER NOT NULL REFERENCES task_event(id),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (attempt_id, plan_id, step)
);
CREATE TRIGGER step_suspect_no_update BEFORE UPDATE ON step_suspect
BEGIN SELECT RAISE(ABORT, 'step_suspect is append-only'); END;
CREATE TRIGGER step_suspect_no_delete BEFORE DELETE ON step_suspect
BEGIN SELECT RAISE(ABORT, 'step_suspect is append-only'); END;
