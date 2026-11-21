-- Phase 1 schema. Status is derived from these rows (src/status.rs), never stored.

CREATE TABLE repo (
    id           INTEGER PRIMARY KEY,
    orca_repo_id TEXT UNIQUE,
    path         TEXT NOT NULL UNIQUE,
    remote       TEXT,
    default_base TEXT NOT NULL,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE workspace (
    id          INTEGER PRIMARY KEY,
    orca_id     TEXT NOT NULL UNIQUE,
    repo_id     INTEGER NOT NULL REFERENCES repo(id),
    path        TEXT NOT NULL,
    branch      TEXT,
    orca_run_id TEXT,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- Per-account Claude configs that task worktrees are trusted into (D-6).
CREATE TABLE workspace_claude_config (
    workspace_id INTEGER NOT NULL REFERENCES workspace(id),
    path         TEXT NOT NULL,
    PRIMARY KEY (workspace_id, path)
);

CREATE TABLE task (
    id           INTEGER PRIMARY KEY,
    workspace_id INTEGER NOT NULL REFERENCES workspace(id),
    parent_id    INTEGER REFERENCES task(id),
    title        TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('build', 'debug', 'misc')),
    brief        TEXT NOT NULL DEFAULT '',
    worktree     TEXT UNIQUE,
    branch       TEXT,
    base         TEXT,
    pr_url       TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE attempt (
    id               INTEGER PRIMARY KEY,
    task_id          INTEGER NOT NULL REFERENCES task(id),
    orca_dispatch_id TEXT NOT NULL UNIQUE,
    orca_task_id     TEXT,
    retry_of         INTEGER REFERENCES attempt(id),
    agent            TEXT,
    spec_path        TEXT,
    started_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    -- Latest worker-list observation; Orca owns worker lifecycle (D-2).
    orca_state       TEXT,
    liveness         TEXT,
    attention        TEXT,
    observed_at      TEXT,
    outcome          TEXT CHECK (outcome IN ('succeeded', 'failed'))
);

CREATE TABLE task_event (
    id              INTEGER PRIMARY KEY,
    task_id         INTEGER NOT NULL REFERENCES task(id),
    attempt_id      INTEGER REFERENCES attempt(id),
    kind            TEXT NOT NULL,
    actor           TEXT NOT NULL,
    body            TEXT,
    orca_message_id TEXT,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX task_event_task ON task_event(task_id, id);

CREATE TABLE question (
    id              INTEGER PRIMARY KEY,
    task_id         INTEGER NOT NULL REFERENCES task(id),
    attempt_id      INTEGER REFERENCES attempt(id),
    orca_message_id TEXT UNIQUE,
    kind            TEXT NOT NULL CHECK (kind IN ('question', 'escalation')),
    text            TEXT NOT NULL,
    options         TEXT,
    stake           TEXT,
    recommendation  TEXT,
    cost_of_waiting TEXT,
    technical       TEXT,
    asked_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    answer          TEXT,
    answered_at     TEXT,
    answered_by     TEXT
);

CREATE TABLE wait (
    id              INTEGER PRIMARY KEY,
    task_id         INTEGER NOT NULL REFERENCES task(id),
    kind            TEXT NOT NULL CHECK (kind IN ('dependency', 'user_input', 'external')),
    reason          TEXT,
    attempt_id      INTEGER REFERENCES attempt(id),
    question_id     INTEGER REFERENCES question(id),
    opened_event_id INTEGER NOT NULL REFERENCES task_event(id),
    opened_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    closed_event_id INTEGER REFERENCES task_event(id),
    closed_at       TEXT
);
CREATE INDEX wait_open ON wait(task_id) WHERE closed_at IS NULL;

-- Raw Orca inbox rows, deduped by Orca message id.
CREATE TABLE orca_message (
    id          TEXT PRIMARY KEY,
    run_id      TEXT,
    type        TEXT NOT NULL,
    from_handle TEXT,
    to_handle   TEXT,
    subject     TEXT,
    body        TEXT,
    payload     TEXT,
    thread_id   TEXT,
    created_at  TEXT,
    raw         TEXT NOT NULL,
    ingested_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- A message is applied once its dispatch maps to an attempt; unmatched ones retry next ingest.
CREATE TABLE orca_message_applied (
    message_id TEXT PRIMARY KEY REFERENCES orca_message(id),
    applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TRIGGER task_event_no_update BEFORE UPDATE ON task_event
BEGIN SELECT RAISE(ABORT, 'task_event is append-only'); END;
CREATE TRIGGER task_event_no_delete BEFORE DELETE ON task_event
BEGIN SELECT RAISE(ABORT, 'task_event is append-only'); END;

CREATE TRIGGER orca_message_no_update BEFORE UPDATE ON orca_message
BEGIN SELECT RAISE(ABORT, 'orca_message is append-only'); END;
CREATE TRIGGER orca_message_no_delete BEFORE DELETE ON orca_message
BEGIN SELECT RAISE(ABORT, 'orca_message is append-only'); END;

CREATE TRIGGER orca_message_applied_no_update BEFORE UPDATE ON orca_message_applied
BEGIN SELECT RAISE(ABORT, 'orca_message_applied is append-only'); END;
CREATE TRIGGER orca_message_applied_no_delete BEFORE DELETE ON orca_message_applied
BEGIN SELECT RAISE(ABORT, 'orca_message_applied is append-only'); END;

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

CREATE TRIGGER question_no_delete BEFORE DELETE ON question
BEGIN SELECT RAISE(ABORT, 'question is append-only'); END;
CREATE TRIGGER question_answer_once BEFORE UPDATE ON question
WHEN OLD.answer IS NOT NULL
  OR NEW.answer IS NULL
  OR NEW.answered_at IS NULL
  OR NEW.id IS NOT OLD.id
  OR NEW.task_id IS NOT OLD.task_id
  OR NEW.attempt_id IS NOT OLD.attempt_id
  OR NEW.orca_message_id IS NOT OLD.orca_message_id
  OR NEW.kind IS NOT OLD.kind
  OR NEW.text IS NOT OLD.text
  OR NEW.options IS NOT OLD.options
  OR NEW.stake IS NOT OLD.stake
  OR NEW.recommendation IS NOT OLD.recommendation
  OR NEW.cost_of_waiting IS NOT OLD.cost_of_waiting
  OR NEW.technical IS NOT OLD.technical
  OR NEW.asked_at IS NOT OLD.asked_at
BEGIN SELECT RAISE(ABORT, 'question is append-only except for answering once'); END;

CREATE TRIGGER attempt_no_delete BEFORE DELETE ON attempt
BEGIN SELECT RAISE(ABORT, 'attempt is append-only'); END;
CREATE TRIGGER attempt_identity_fixed BEFORE UPDATE ON attempt
WHEN NEW.id IS NOT OLD.id
  OR NEW.task_id IS NOT OLD.task_id
  OR NEW.orca_dispatch_id IS NOT OLD.orca_dispatch_id
  OR NEW.retry_of IS NOT OLD.retry_of
  OR NEW.agent IS NOT OLD.agent
  OR NEW.spec_path IS NOT OLD.spec_path
  OR NEW.started_at IS NOT OLD.started_at
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;

CREATE TRIGGER task_no_delete BEFORE DELETE ON task
BEGIN SELECT RAISE(ABORT, 'tasks are never deleted; cancel them'); END;
