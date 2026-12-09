-- The user's decisions, mined from the coordinator chat for reviewers (D-24). Every table is
-- append-only; quote text lives here and in nothing sr logs or serves.

-- A coordinator chat that ran a command on a task. `config_dir` is the absolute
-- $CLAUDE_CONFIG_DIR the command ran under, or NULL.
CREATE TABLE task_chat (
    id          INTEGER PRIMARY KEY,
    task_id     INTEGER NOT NULL REFERENCES task(id),
    session_id  TEXT NOT NULL CHECK (length(session_id) = 36),
    config_dir  TEXT,
    command     TEXT NOT NULL,
    recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (task_id, session_id)
);

-- One mining run. `status` ok|cached|no_chat|no_transcript|failed|disabled; `reason` is short
-- and never holds the model's output or the input.
CREATE TABLE decision_mining (
    id               INTEGER PRIMARY KEY,
    task_id          INTEGER NOT NULL REFERENCES task(id),
    at               TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    status           TEXT NOT NULL CHECK (status IN
                       ('ok', 'cached', 'no_chat', 'no_transcript', 'failed', 'disabled')),
    reason           TEXT,
    input_sha256     TEXT,
    cached_from      INTEGER REFERENCES decision_mining(id),
    chats_found      INTEGER NOT NULL DEFAULT 0,
    chats_missing    INTEGER NOT NULL DEFAULT 0,
    entries_read     INTEGER NOT NULL DEFAULT 0,
    truncated_before TEXT,
    rejected         INTEGER NOT NULL DEFAULT 0,
    model            TEXT,
    effort           TEXT,
    usage            TEXT
);

-- A verified decision: `quote` is a span of the user's own text, the rest comes from the chat
-- entry it was found in. kind is message|answer.
CREATE TABLE mined_decision (
    id           INTEGER PRIMARY KEY,
    mining_id    INTEGER NOT NULL REFERENCES decision_mining(id),
    key          TEXT NOT NULL,
    session_id   TEXT NOT NULL,
    message_uuid TEXT NOT NULL,
    at           TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('message', 'answer')),
    quote        TEXT NOT NULL,
    context      TEXT,
    UNIQUE (mining_id, key)
);

-- The user's corrections. `quote` and `at` are set for `add` only.
CREATE TABLE decision_edit (
    id         INTEGER PRIMARY KEY,
    task_id    INTEGER NOT NULL REFERENCES task(id),
    action     TEXT NOT NULL CHECK (action IN ('drop', 'add', 'restore')),
    key        TEXT NOT NULL,
    quote      TEXT,
    at         TEXT,
    reason     TEXT,
    actor      TEXT NOT NULL,
    event_id   INTEGER NOT NULL REFERENCES task_event(id),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

-- The log exactly as a reviewer was given it. `entries` is a JSON list; `no_log_reason` is set
-- when it is empty for a reason other than the user having dropped everything.
CREATE TABLE decision_snapshot (
    id               INTEGER PRIMARY KEY,
    task_id          INTEGER NOT NULL REFERENCES task(id),
    mining_id        INTEGER REFERENCES decision_mining(id),
    entries          TEXT NOT NULL,
    no_log_reason    TEXT,
    stale_since      TEXT,
    truncated_before TEXT,
    created_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TRIGGER task_chat_no_update BEFORE UPDATE ON task_chat
BEGIN SELECT RAISE(ABORT, 'task_chat is append-only'); END;
CREATE TRIGGER task_chat_no_delete BEFORE DELETE ON task_chat
BEGIN SELECT RAISE(ABORT, 'task_chat is append-only'); END;
CREATE TRIGGER decision_mining_no_update BEFORE UPDATE ON decision_mining
BEGIN SELECT RAISE(ABORT, 'decision_mining is append-only'); END;
CREATE TRIGGER decision_mining_no_delete BEFORE DELETE ON decision_mining
BEGIN SELECT RAISE(ABORT, 'decision_mining is append-only'); END;
CREATE TRIGGER mined_decision_no_update BEFORE UPDATE ON mined_decision
BEGIN SELECT RAISE(ABORT, 'mined_decision is append-only'); END;
CREATE TRIGGER mined_decision_no_delete BEFORE DELETE ON mined_decision
BEGIN SELECT RAISE(ABORT, 'mined_decision is append-only'); END;
CREATE TRIGGER decision_edit_no_update BEFORE UPDATE ON decision_edit
BEGIN SELECT RAISE(ABORT, 'decision_edit is append-only'); END;
CREATE TRIGGER decision_edit_no_delete BEFORE DELETE ON decision_edit
BEGIN SELECT RAISE(ABORT, 'decision_edit is append-only'); END;
CREATE TRIGGER decision_snapshot_no_update BEFORE UPDATE ON decision_snapshot
BEGIN SELECT RAISE(ABORT, 'decision_snapshot is append-only'); END;
CREATE TRIGGER decision_snapshot_no_delete BEFORE DELETE ON decision_snapshot
BEGIN SELECT RAISE(ABORT, 'decision_snapshot is append-only'); END;

-- The log a review attempt used, fixed in the insert that creates the attempt. NULL on
-- attempts from before this, and on every attempt that is not a review.
ALTER TABLE attempt ADD COLUMN decision_snapshot_id INTEGER REFERENCES decision_snapshot(id);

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
  OR NEW.base_pin_sha IS NOT OLD.base_pin_sha
  OR NEW.base_pin_ref IS NOT OLD.base_pin_ref
  OR NEW.base_pin_local IS NOT OLD.base_pin_local
  OR NEW.base_pin_at IS NOT OLD.base_pin_at
  OR NEW.orca_run_id IS NOT OLD.orca_run_id
  OR NEW.decision_snapshot_id IS NOT OLD.decision_snapshot_id
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;
