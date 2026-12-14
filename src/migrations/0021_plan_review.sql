-- Adversarial plan review before the user's approval (D-33).
-- Rebuilds `attempt`, which needs foreign keys off; db::migrate handles that.

-- `attempt` is rebuilt to admit the plan_reviewer role and the plan-reviewer config role; both
-- triggers the drop removes are recreated below, attempt_identity_fixed as of 0016.
CREATE TABLE attempt_new (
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
    outcome          TEXT CHECK (outcome IN ('succeeded', 'failed')),
    failed_stage     TEXT,
    last_error       TEXT,
    terminal         TEXT,
    role             TEXT CHECK (role IN ('builder', 'reviewer', 'validator', 'adjudicator',
                                    'plan_reviewer')),
    plan_id          INTEGER REFERENCES plan(id),
    base_sha         TEXT,
    head_sha         TEXT,
    untracked_at_start TEXT,
    config_role      TEXT
                     CHECK (config_role IN ('planner', 'builder', 'reviewer', 're-review',
                                            'validator', 'adjudicator', 'plan-reviewer')),
    model            TEXT,
    effort           TEXT,
    lean             TEXT CHECK (lean IN ('on', 'off', 'skipped')),
    doc_id           INTEGER REFERENCES doc(id),
    base_pin_sha     TEXT,
    base_pin_ref     TEXT,
    base_pin_local   INTEGER CHECK (base_pin_local IN (0, 1)),
    base_pin_at      TEXT,
    orca_run_id      TEXT,
    decision_snapshot_id INTEGER REFERENCES decision_snapshot(id),
    base_pin_source  TEXT
                     CHECK (base_pin_source IN ('origin', 'no_origin', 'local', 'predecessor',
                                                'start_sha'))
);
INSERT INTO attempt_new(id, task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path,
                        started_at, orca_state, liveness, attention, observed_at, outcome,
                        failed_stage, last_error, terminal, role, plan_id, base_sha, head_sha,
                        untracked_at_start, config_role, model, effort, lean, doc_id,
                        base_pin_sha, base_pin_ref, base_pin_local, base_pin_at,
                        orca_run_id, decision_snapshot_id, base_pin_source)
SELECT id, task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path,
       started_at, orca_state, liveness, attention, observed_at, outcome,
       failed_stage, last_error, terminal, role, plan_id, base_sha, head_sha,
       untracked_at_start, config_role, model, effort, lean, doc_id,
       base_pin_sha, base_pin_ref, base_pin_local, base_pin_at,
       orca_run_id, decision_snapshot_id, base_pin_source FROM attempt;
-- stack_send_back_insert_ok (0018) reads attempt, so it is dropped across the rebuild.
DROP TRIGGER stack_send_back_insert_ok;
DROP TABLE attempt;
ALTER TABLE attempt_new RENAME TO attempt;
CREATE TRIGGER stack_send_back_insert_ok BEFORE INSERT ON stack_send_back
BEGIN
    SELECT RAISE(ABORT, 'a send-back names a member of its stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack_member
                      WHERE stack_id = NEW.stack_id AND task_id = NEW.task_id);
    SELECT RAISE(ABORT, 'a send-back names an attempt of its task')
    WHERE NOT EXISTS (SELECT 1 FROM attempt WHERE id = NEW.attempt_id AND task_id = NEW.task_id);
END;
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

-- Whether a plan-review verdict must pass before the revision's approval. Existing rows read 0,
-- so a plan already waiting for approval keeps waiting and is never sent to review.
ALTER TABLE plan ADD COLUMN review_required INTEGER NOT NULL DEFAULT 0
  CHECK (review_required IN (0, 1));

-- A plan reviewer's verdict on one revision. Separate from `verdict`, which carries a head_sha
-- and is read by the code-review and gate logic, so no such path can count a plan verdict.
CREATE TABLE plan_verdict (
    id           INTEGER PRIMARY KEY,
    task_id      INTEGER NOT NULL REFERENCES task(id),
    attempt_id   INTEGER NOT NULL UNIQUE REFERENCES attempt(id),
    plan_id      INTEGER NOT NULL REFERENCES plan(id),
    result       TEXT NOT NULL CHECK (result IN ('pass', 'fail')),
    body         TEXT NOT NULL,
    event_id     INTEGER NOT NULL REFERENCES task_event(id),
    submitted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX plan_verdict_plan ON plan_verdict(plan_id);
CREATE TRIGGER plan_verdict_no_update BEFORE UPDATE ON plan_verdict
BEGIN SELECT RAISE(ABORT, 'plan_verdict is append-only'); END;
CREATE TRIGGER plan_verdict_no_delete BEFORE DELETE ON plan_verdict
BEGIN SELECT RAISE(ABORT, 'plan_verdict is append-only'); END;
