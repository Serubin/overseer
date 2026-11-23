-- The lean-settings file sr writes into a task worktree, and whether each attempt ran lean.

-- One row per task worktree; cleanup removes the file only while its hash still matches.
CREATE TABLE lean_file (
    task_id     INTEGER NOT NULL REFERENCES task(id),
    worktree    TEXT NOT NULL,
    path        TEXT NOT NULL,
    sha256      TEXT NOT NULL,
    created_dir INTEGER NOT NULL DEFAULT 0 CHECK (created_dir IN (0, 1)),
    written_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (task_id, worktree)
);

-- NULL for attempts that started before this migration.
ALTER TABLE attempt ADD COLUMN lean TEXT CHECK (lean IN ('on', 'off', 'skipped'));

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
  OR NEW.lean IS NOT OLD.lean
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;
