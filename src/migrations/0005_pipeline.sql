-- Plan, review and validation-gate pipeline for build and debug tasks (D-14).

-- Build and debug tasks from before the pipeline keep the pre-pipeline flow for good.
ALTER TABLE task ADD COLUMN legacy INTEGER NOT NULL DEFAULT 0 CHECK (legacy IN (0, 1));
UPDATE task SET legacy = 1 WHERE kind IN ('build', 'debug');
CREATE TRIGGER task_legacy_fixed BEFORE UPDATE ON task
WHEN NEW.legacy IS NOT OLD.legacy
BEGIN SELECT RAISE(ABORT, 'task.legacy is fixed at migration'); END;

-- NULL role is a builder; reviewers and validators record the commit range they judge.
ALTER TABLE attempt ADD COLUMN role TEXT CHECK (role IN ('builder', 'reviewer', 'validator'));
ALTER TABLE attempt ADD COLUMN plan_id INTEGER REFERENCES plan(id);
ALTER TABLE attempt ADD COLUMN base_sha TEXT;
ALTER TABLE attempt ADD COLUMN head_sha TEXT;
-- JSON list of loose untracked files at a reviewer's or validator's start (flow::loose_files).
ALTER TABLE attempt ADD COLUMN untracked_at_start TEXT;

DROP TRIGGER attempt_identity_fixed;
CREATE TRIGGER attempt_identity_fixed BEFORE UPDATE ON attempt
WHEN NEW.id IS NOT OLD.id
  OR NEW.task_id IS NOT OLD.task_id
  OR NEW.orca_dispatch_id IS NOT OLD.orca_dispatch_id
  OR NEW.retry_of IS NOT OLD.retry_of
  OR NEW.agent IS NOT OLD.agent
  OR NEW.spec_path IS NOT OLD.spec_path
  OR NEW.started_at IS NOT OLD.started_at
  OR NEW.role IS NOT OLD.role
  OR NEW.plan_id IS NOT OLD.plan_id
  OR NEW.base_sha IS NOT OLD.base_sha
  OR NEW.head_sha IS NOT OLD.head_sha
  OR NEW.untracked_at_start IS NOT OLD.untracked_at_start
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;

CREATE TABLE plan (
    id           INTEGER PRIMARY KEY,
    task_id      INTEGER NOT NULL REFERENCES task(id),
    revision     INTEGER NOT NULL CHECK (revision > 0),
    body         TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    steps        TEXT NOT NULL,
    attempt_id   INTEGER REFERENCES attempt(id),
    event_id     INTEGER NOT NULL REFERENCES task_event(id),
    submitted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (task_id, revision)
);

CREATE TABLE plan_decision (
    id         INTEGER PRIMARY KEY,
    plan_id    INTEGER NOT NULL UNIQUE REFERENCES plan(id),
    decision   TEXT NOT NULL CHECK (decision IN ('approved', 'changes_requested')),
    note       TEXT,
    actor      TEXT NOT NULL,
    event_id   INTEGER NOT NULL REFERENCES task_event(id),
    decided_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE verdict (
    id           INTEGER PRIMARY KEY,
    task_id      INTEGER NOT NULL REFERENCES task(id),
    attempt_id   INTEGER NOT NULL UNIQUE REFERENCES attempt(id),
    role         TEXT NOT NULL CHECK (role IN ('reviewer', 'validator')),
    plan_id      INTEGER NOT NULL REFERENCES plan(id),
    result       TEXT NOT NULL CHECK (result IN ('pass', 'fail')),
    head_sha     TEXT NOT NULL,
    body         TEXT NOT NULL,
    event_id     INTEGER NOT NULL REFERENCES task_event(id),
    submitted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TRIGGER plan_no_update BEFORE UPDATE ON plan
BEGIN SELECT RAISE(ABORT, 'plan is append-only'); END;
CREATE TRIGGER plan_no_delete BEFORE DELETE ON plan
BEGIN SELECT RAISE(ABORT, 'plan is append-only'); END;
CREATE TRIGGER plan_decision_no_update BEFORE UPDATE ON plan_decision
BEGIN SELECT RAISE(ABORT, 'plan_decision is append-only'); END;
CREATE TRIGGER plan_decision_no_delete BEFORE DELETE ON plan_decision
BEGIN SELECT RAISE(ABORT, 'plan_decision is append-only'); END;
CREATE TRIGGER verdict_no_update BEFORE UPDATE ON verdict
BEGIN SELECT RAISE(ABORT, 'verdict is append-only'); END;
CREATE TRIGGER verdict_no_delete BEFORE DELETE ON verdict
BEGIN SELECT RAISE(ABORT, 'verdict is append-only'); END;

-- SQLite cannot alter a CHECK, so `wait` is rebuilt to admit the plan_approval kind.
DROP TRIGGER wait_no_delete;
DROP TRIGGER wait_close_only;
DROP INDEX wait_open;
CREATE TABLE wait_new (
    id              INTEGER PRIMARY KEY,
    task_id         INTEGER NOT NULL REFERENCES task(id),
    kind            TEXT NOT NULL
                    CHECK (kind IN ('dependency', 'user_input', 'external', 'plan_approval')),
    reason          TEXT,
    attempt_id      INTEGER REFERENCES attempt(id),
    question_id     INTEGER REFERENCES question(id),
    opened_event_id INTEGER NOT NULL REFERENCES task_event(id),
    opened_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    closed_event_id INTEGER REFERENCES task_event(id),
    closed_at       TEXT
);
INSERT INTO wait_new SELECT id, task_id, kind, reason, attempt_id, question_id, opened_event_id,
                            opened_at, closed_event_id, closed_at FROM wait;
DROP TABLE wait;
ALTER TABLE wait_new RENAME TO wait;
CREATE INDEX wait_open ON wait(task_id) WHERE closed_at IS NULL;
CREATE TRIGGER wait_no_delete BEFORE DELETE ON wait
BEGIN SELECT RAISE(ABORT, 'wait is append-only'); END;
CREATE TRIGGER wait_close_only BEFORE UPDATE ON wait
WHEN OLD.closed_at IS NOT NULL
  OR NEW.closed_at IS NULL
  OR NEW.closed_event_id IS NULL
  OR NEW.id IS NOT OLD.id
  OR NEW.task_id IS NOT OLD.task_id
  OR NEW.kind IS NOT OLD.kind
  OR NEW.reason IS NOT OLD.reason
  OR NEW.attempt_id IS NOT OLD.attempt_id
  OR NEW.question_id IS NOT OLD.question_id
  OR NEW.opened_event_id IS NOT OLD.opened_event_id
  OR NEW.opened_at IS NOT OLD.opened_at
BEGIN SELECT RAISE(ABORT, 'wait is append-only except for closing once'); END;
