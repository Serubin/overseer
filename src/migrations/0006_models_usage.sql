-- Model and effort per worker start, and token usage per attempt read from Claude transcripts.

-- The config role whose model setting the attempt ran with; a planner is a builder-role attempt.
ALTER TABLE attempt ADD COLUMN config_role TEXT
    CHECK (config_role IN ('planner', 'builder', 'reviewer', 're-review', 'validator'));
ALTER TABLE attempt ADD COLUMN model TEXT;
ALTER TABLE attempt ADD COLUMN effort TEXT;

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
  OR NEW.config_role IS NOT OLD.config_role
  OR NEW.model IS NOT OLD.model
  OR NEW.effort IS NOT OLD.effort
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;

-- Whether an attempt's usage was looked for; a cache that a rescan replaces, not history.
CREATE TABLE attempt_usage_scan (
    attempt_id INTEGER PRIMARY KEY REFERENCES attempt(id),
    state      TEXT NOT NULL CHECK (state IN ('known', 'unknown', 'not_collected')),
    sessions   INTEGER NOT NULL DEFAULT 0,
    detail     TEXT,
    scanned_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE attempt_usage (
    attempt_id         INTEGER NOT NULL REFERENCES attempt(id),
    model              TEXT NOT NULL,
    input_tokens       INTEGER NOT NULL,
    cache_write_tokens INTEGER NOT NULL,
    cache_read_tokens  INTEGER NOT NULL,
    output_tokens      INTEGER NOT NULL,
    messages           INTEGER NOT NULL,
    PRIMARY KEY (attempt_id, model)
);

-- Attempts that settled before this migration wait for `sr stats --backfill`.
INSERT INTO attempt_usage_scan(attempt_id, state, detail)
SELECT id, 'not_collected', 'settled before usage tracking; run sr stats --backfill'
FROM attempt
WHERE outcome IS NOT NULL
   OR orca_state IN ('succeeded', 'failed', 'stopped', 'canceled', 'cancelled')
   OR liveness = 'exited';
