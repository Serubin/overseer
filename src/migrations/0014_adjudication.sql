-- Adjudicating failed validation steps (D-25).
-- Rebuilds `attempt`, which needs foreign keys off; db::migrate handles that.

-- SQLite cannot alter a CHECK, so `attempt` is rebuilt to admit the adjudicator role. Dropping
-- the table drops attempt_no_delete and attempt_identity_fixed; both are recreated below.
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
    role             TEXT CHECK (role IN ('builder', 'reviewer', 'validator', 'adjudicator')),
    plan_id          INTEGER REFERENCES plan(id),
    base_sha         TEXT,
    head_sha         TEXT,
    untracked_at_start TEXT,
    config_role      TEXT
                     CHECK (config_role IN ('planner', 'builder', 'reviewer', 're-review',
                                            'validator', 'adjudicator')),
    model            TEXT,
    effort           TEXT,
    lean             TEXT CHECK (lean IN ('on', 'off', 'skipped')),
    doc_id           INTEGER REFERENCES doc(id),
    base_pin_sha     TEXT,
    base_pin_ref     TEXT,
    base_pin_local   INTEGER CHECK (base_pin_local IN (0, 1)),
    base_pin_at      TEXT,
    orca_run_id      TEXT,
    decision_snapshot_id INTEGER REFERENCES decision_snapshot(id)
);
INSERT INTO attempt_new(id, task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path,
                        started_at, orca_state, liveness, attention, observed_at, outcome,
                        failed_stage, last_error, terminal, role, plan_id, base_sha, head_sha,
                        untracked_at_start, config_role, model, effort, lean, doc_id,
                        base_pin_sha, base_pin_ref, base_pin_local, base_pin_at, orca_run_id,
                        decision_snapshot_id)
SELECT id, task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path,
       started_at, orca_state, liveness, attention, observed_at, outcome,
       failed_stage, last_error, terminal, role, plan_id, base_sha, head_sha,
       untracked_at_start, config_role, model, effort, lean, doc_id,
       base_pin_sha, base_pin_ref, base_pin_local, base_pin_at, orca_run_id,
       decision_snapshot_id FROM attempt;
DROP TABLE attempt;
ALTER TABLE attempt_new RENAME TO attempt;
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
  OR NEW.orca_run_id IS NOT OLD.orca_run_id
  OR NEW.decision_snapshot_id IS NOT OLD.decision_snapshot_id
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;

-- Validator verdicts count refused steps (the gate was not allowed to run them). NULL on rows
-- from before this migration and on reviews; only a verdict with a number is adjudicated.
ALTER TABLE verdict ADD COLUMN refused_steps INTEGER CHECK (refused_steps IS NULL OR refused_steps >= 0);

-- The steps the user named as real when accepting an adjudicated verdict (a JSON array), and
-- the amendment accepting it applied, if any.
ALTER TABLE verdict_decision ADD COLUMN real_steps TEXT;
ALTER TABLE verdict_decision ADD COLUMN amendment_plan_id INTEGER REFERENCES plan(id);

-- One adjudication per failed validator verdict. `attempt_id` is NULL when every step was
-- carried forward and no worker ran.
CREATE TABLE adjudication (
    id                INTEGER PRIMARY KEY,
    task_id           INTEGER NOT NULL REFERENCES task(id),
    verdict_id        INTEGER NOT NULL UNIQUE REFERENCES verdict(id),
    attempt_id        INTEGER UNIQUE REFERENCES attempt(id),
    plan_id           INTEGER NOT NULL REFERENCES plan(id),
    base_sha          TEXT,
    head_sha          TEXT NOT NULL,
    real_count        INTEGER NOT NULL DEFAULT 0 CHECK (real_count >= 0),
    not_real_count    INTEGER NOT NULL DEFAULT 0 CHECK (not_real_count >= 0),
    unsure_count      INTEGER NOT NULL DEFAULT 0 CHECK (unsure_count >= 0),
    waived_count      INTEGER NOT NULL DEFAULT 0 CHECK (waived_count >= 0),
    fixed_count       INTEGER NOT NULL DEFAULT 0 CHECK (fixed_count >= 0),
    carried_count     INTEGER NOT NULL DEFAULT 0 CHECK (carried_count >= 0),
    amendment_plan_id INTEGER REFERENCES plan(id),
    signal_ok         INTEGER NOT NULL CHECK (signal_ok IN (0, 1)),
    event_id          INTEGER NOT NULL REFERENCES task_event(id),
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE adjudication_ruling (
    id              INTEGER PRIMARY KEY,
    adjudication_id INTEGER NOT NULL REFERENCES adjudication(id),
    step            INTEGER NOT NULL CHECK (step > 0),
    step_sha256     TEXT NOT NULL,
    ruling          TEXT NOT NULL CHECK (ruling IN ('real', 'not_real', 'unsure')),
    reason          TEXT CHECK (reason IN ('gate_cannot_run', 'fails_at_base', 'step_wrong',
                                           'external_change')),
    action          TEXT CHECK (action IN ('waive', 'fix')),
    why             TEXT,
    evidence        TEXT NOT NULL DEFAULT '[]',
    new_step        TEXT,
    assertion_old   TEXT,
    assertion_new   TEXT,
    fix_check       INTEGER REFERENCES adjudication_rerun(id),
    carried_from    INTEGER REFERENCES adjudication(id),
    UNIQUE (adjudication_id, step),
    CHECK ((ruling = 'not_real') = (reason IS NOT NULL AND action IS NOT NULL))
);

-- A rerun of a step by `sr adjudicate exec`, in a clone at the pinned base or the judged HEAD.
CREATE TABLE adjudication_rerun (
    id            INTEGER PRIMARY KEY,
    task_id       INTEGER NOT NULL REFERENCES task(id),
    attempt_id    INTEGER NOT NULL REFERENCES attempt(id),
    step          INTEGER NOT NULL CHECK (step > 0),
    side          TEXT NOT NULL CHECK (side IN ('base', 'head')),
    sha           TEXT NOT NULL,
    command       TEXT NOT NULL,
    exit_status   INTEGER,
    timed_out     INTEGER NOT NULL CHECK (timed_out IN (0, 1)),
    duration_ms   INTEGER NOT NULL CHECK (duration_ms >= 0),
    excerpt       TEXT NOT NULL,
    output_sha256 TEXT NOT NULL,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX adjudication_rerun_attempt ON adjudication_rerun(attempt_id, step);

CREATE TRIGGER adjudication_no_update BEFORE UPDATE ON adjudication
BEGIN SELECT RAISE(ABORT, 'adjudication is append-only'); END;
CREATE TRIGGER adjudication_no_delete BEFORE DELETE ON adjudication
BEGIN SELECT RAISE(ABORT, 'adjudication is append-only'); END;
CREATE TRIGGER adjudication_ruling_no_update BEFORE UPDATE ON adjudication_ruling
BEGIN SELECT RAISE(ABORT, 'adjudication_ruling is append-only'); END;
CREATE TRIGGER adjudication_ruling_no_delete BEFORE DELETE ON adjudication_ruling
BEGIN SELECT RAISE(ABORT, 'adjudication_ruling is append-only'); END;
CREATE TRIGGER adjudication_rerun_no_update BEFORE UPDATE ON adjudication_rerun
BEGIN SELECT RAISE(ABORT, 'adjudication_rerun is append-only'); END;
CREATE TRIGGER adjudication_rerun_no_delete BEFORE DELETE ON adjudication_rerun
BEGIN SELECT RAISE(ABORT, 'adjudication_rerun is append-only'); END;
