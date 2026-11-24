-- Doc tasks (D-18): spec and plan-only work stored as append-only revisions, never merged.
-- Rebuilds `task` and `wait`, which needs foreign keys off; db::migrate handles that.

-- SQLite cannot alter a CHECK, so `task` is rebuilt to admit kind 'doc' and gain `review`.
-- Dropping the table drops task_no_delete and task_legacy_fixed; they are recreated below.
CREATE TABLE task_new (
    id           INTEGER PRIMARY KEY,
    workspace_id INTEGER NOT NULL REFERENCES workspace(id),
    parent_id    INTEGER REFERENCES task(id),
    title        TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('build', 'debug', 'misc', 'doc')),
    brief        TEXT NOT NULL DEFAULT '',
    worktree     TEXT UNIQUE,
    branch       TEXT,
    base         TEXT,
    pr_url       TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    legacy       INTEGER NOT NULL DEFAULT 0 CHECK (legacy IN (0, 1)),
    start_sha    TEXT,
    -- A doc task whose first revision gets one review before the user sees it.
    review       INTEGER NOT NULL DEFAULT 0 CHECK (review IN (0, 1)),
    CHECK (review = 0 OR kind = 'doc')
);
INSERT INTO task_new(id, workspace_id, parent_id, title, kind, brief, worktree, branch, base,
                     pr_url, created_at, legacy, start_sha)
SELECT id, workspace_id, parent_id, title, kind, brief, worktree, branch, base,
       pr_url, created_at, legacy, start_sha FROM task;
DROP TABLE task;
ALTER TABLE task_new RENAME TO task;
CREATE TRIGGER task_no_delete BEFORE DELETE ON task
BEGIN SELECT RAISE(ABORT, 'tasks are never deleted; cancel them'); END;
CREATE TRIGGER task_legacy_fixed BEFORE UPDATE ON task
WHEN NEW.legacy IS NOT OLD.legacy
BEGIN SELECT RAISE(ABORT, 'task.legacy is fixed at migration'); END;
CREATE TRIGGER task_review_fixed BEFORE UPDATE ON task
WHEN NEW.review IS NOT OLD.review
BEGIN SELECT RAISE(ABORT, 'task.review is fixed at creation'); END;

-- `wait` is rebuilt to admit the doc_approval kind.
DROP TRIGGER wait_no_delete;
DROP TRIGGER wait_close_only;
DROP INDEX wait_open;
CREATE TABLE wait_new (
    id              INTEGER PRIMARY KEY,
    task_id         INTEGER NOT NULL REFERENCES task(id),
    kind            TEXT NOT NULL
                    CHECK (kind IN ('dependency', 'user_input', 'external', 'plan_approval',
                                    'doc_approval')),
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

CREATE TABLE doc (
    id           INTEGER PRIMARY KEY,
    task_id      INTEGER NOT NULL REFERENCES task(id),
    revision     INTEGER NOT NULL CHECK (revision > 0),
    body         TEXT NOT NULL,
    sha256       TEXT NOT NULL,
    attempt_id   INTEGER REFERENCES attempt(id),
    event_id     INTEGER NOT NULL REFERENCES task_event(id),
    submitted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (task_id, revision)
);

CREATE TABLE doc_decision (
    id         INTEGER PRIMARY KEY,
    doc_id     INTEGER NOT NULL UNIQUE REFERENCES doc(id),
    decision   TEXT NOT NULL CHECK (decision IN ('approved', 'changes_requested')),
    note       TEXT,
    actor      TEXT NOT NULL,
    event_id   INTEGER NOT NULL REFERENCES task_event(id),
    decided_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- A doc reviewer's verdict on one revision (the optional single review).
CREATE TABLE doc_verdict (
    id           INTEGER PRIMARY KEY,
    task_id      INTEGER NOT NULL REFERENCES task(id),
    attempt_id   INTEGER NOT NULL UNIQUE REFERENCES attempt(id),
    doc_id       INTEGER NOT NULL REFERENCES doc(id),
    result       TEXT NOT NULL CHECK (result IN ('pass', 'fail')),
    body         TEXT NOT NULL,
    event_id     INTEGER NOT NULL REFERENCES task_event(id),
    submitted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TRIGGER doc_no_update BEFORE UPDATE ON doc
BEGIN SELECT RAISE(ABORT, 'doc is append-only'); END;
CREATE TRIGGER doc_no_delete BEFORE DELETE ON doc
BEGIN SELECT RAISE(ABORT, 'doc is append-only'); END;
CREATE TRIGGER doc_decision_no_update BEFORE UPDATE ON doc_decision
BEGIN SELECT RAISE(ABORT, 'doc_decision is append-only'); END;
CREATE TRIGGER doc_decision_no_delete BEFORE DELETE ON doc_decision
BEGIN SELECT RAISE(ABORT, 'doc_decision is append-only'); END;
CREATE TRIGGER doc_verdict_no_update BEFORE UPDATE ON doc_verdict
BEGIN SELECT RAISE(ABORT, 'doc_verdict is append-only'); END;
CREATE TRIGGER doc_verdict_no_delete BEFORE DELETE ON doc_verdict
BEGIN SELECT RAISE(ABORT, 'doc_verdict is append-only'); END;

-- The revision a doc reviewer judges.
ALTER TABLE attempt ADD COLUMN doc_id INTEGER REFERENCES doc(id);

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
  OR NEW.doc_id IS NOT OLD.doc_id
  OR NEW.base_sha IS NOT OLD.base_sha
  OR NEW.head_sha IS NOT OLD.head_sha
  OR NEW.untracked_at_start IS NOT OLD.untracked_at_start
  OR NEW.config_role IS NOT OLD.config_role
  OR NEW.model IS NOT OLD.model
  OR NEW.effort IS NOT OLD.effort
  OR NEW.lean IS NOT OLD.lean
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;
