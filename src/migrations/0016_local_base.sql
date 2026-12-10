-- Local bases: a task can start from an unpushed branch (`--base-local`) or from another task's
-- branch (`--after`). Existing tasks are remote-based, as before.
ALTER TABLE task ADD COLUMN base_kind TEXT NOT NULL DEFAULT 'remote'
  CHECK (base_kind IN ('remote', 'local'));
ALTER TABLE task ADD COLUMN base_task_id INTEGER REFERENCES task(id)
  CHECK (base_task_id IS NULL OR base_kind = 'local');

-- The base is fixed when the worktree is created.
CREATE TRIGGER task_base_fixed BEFORE UPDATE ON task
WHEN OLD.start_sha IS NOT NULL
  AND (NEW.base IS NOT OLD.base
    OR NEW.base_kind IS NOT OLD.base_kind
    OR NEW.base_task_id IS NOT OLD.base_task_id)
BEGIN SELECT RAISE(ABORT, 'task base is fixed once the worktree exists'); END;

-- How a reviewer's or validator's pin was resolved; NULL on attempts from before this.
ALTER TABLE attempt ADD COLUMN base_pin_source TEXT
  CHECK (base_pin_source IN ('origin', 'no_origin', 'local', 'predecessor', 'start_sha'));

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
  OR NEW.base_pin_source IS NOT OLD.base_pin_source
  OR NEW.orca_run_id IS NOT OLD.orca_run_id
  OR NEW.decision_snapshot_id IS NOT OLD.decision_snapshot_id
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;
