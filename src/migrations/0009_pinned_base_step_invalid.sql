-- Pinned review and validation base, and the validator's step_invalid result (D-19).

-- The base commit a reviewer or validator was told to compare against, fixed at its start.
ALTER TABLE attempt ADD COLUMN base_pin_sha TEXT;
ALTER TABLE attempt ADD COLUMN base_pin_ref TEXT;
ALTER TABLE attempt ADD COLUMN base_pin_local INTEGER CHECK (base_pin_local IN (0, 1));
ALTER TABLE attempt ADD COLUMN base_pin_at TEXT;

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
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;

-- Validator verdicts count failed and step_invalid steps; `result` stays pass|fail, so any
-- non-pass step reads as a fail. Reviews and older rows keep NULL and 0.
ALTER TABLE verdict ADD COLUMN failed_steps INTEGER CHECK (failed_steps IS NULL OR failed_steps >= 0);
ALTER TABLE verdict ADD COLUMN invalid_steps INTEGER NOT NULL DEFAULT 0 CHECK (invalid_steps >= 0);

-- The user's answer to a verdict with step_invalid results; not an attempt event, because
-- pipeline::load takes an attempt's last event as its end.
CREATE TABLE verdict_decision (
    id         INTEGER PRIMARY KEY,
    verdict_id INTEGER NOT NULL UNIQUE REFERENCES verdict(id),
    decision   TEXT NOT NULL CHECK (decision IN ('accepted', 'revise')),
    note       TEXT,
    actor      TEXT NOT NULL,
    event_id   INTEGER NOT NULL REFERENCES task_event(id),
    decided_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK (decision = 'accepted' OR note IS NOT NULL)
);
CREATE TRIGGER verdict_decision_no_update BEFORE UPDATE ON verdict_decision
BEGIN SELECT RAISE(ABORT, 'verdict_decision is append-only'); END;
CREATE TRIGGER verdict_decision_no_delete BEFORE DELETE ON verdict_decision
BEGIN SELECT RAISE(ABORT, 'verdict_decision is append-only'); END;
