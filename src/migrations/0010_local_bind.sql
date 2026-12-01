-- Per-task Orca runs for `--local-bind` (D-20).

-- The run a task dispatches on; NULL is the workspace's run. Mutable: bind, take, unbind.
ALTER TABLE task ADD COLUMN orca_run_id TEXT;

-- The run a dispatch was started on. NULL on attempts from before 0010 means the workspace run.
ALTER TABLE attempt ADD COLUMN orca_run_id TEXT;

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
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;
