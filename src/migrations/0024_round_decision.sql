-- A fresh worker decides at the failed-round limit, under a hard cap (D-36).
-- Rebuilds `attempt`, which needs foreign keys off; db::migrate handles that.

-- `attempt` is rebuilt to admit the round_decider role and the round-decider config role; the
-- triggers the drop removes are recreated as of 0021.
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
                                    'plan_reviewer', 'round_decider')),
    plan_id          INTEGER REFERENCES plan(id),
    base_sha         TEXT,
    head_sha         TEXT,
    untracked_at_start TEXT,
    config_role      TEXT
                     CHECK (config_role IN ('planner', 'builder', 'reviewer', 're-review',
                                            'validator', 'adjudicator', 'plan-reviewer',
                                            'round-decider')),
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

-- Which round flow the task runs under, fixed at creation: `legacy` as before D-36, `cap` the
-- hard cap alone (doc and stack), `agent` the cap and the round decider (build and debug).
ALTER TABLE task ADD COLUMN round_rules TEXT NOT NULL DEFAULT 'legacy'
    CHECK (round_rules IN ('legacy', 'cap', 'agent'));

-- Open tasks with no worktree and no attempt have not started: they get the new flow.
UPDATE task SET round_rules = CASE WHEN kind IN ('build', 'debug') THEN 'agent' ELSE 'cap' END
WHERE kind IN ('build', 'debug', 'doc', 'stack') AND legacy = 0 AND worktree IS NULL
  AND NOT EXISTS (SELECT 1 FROM attempt a WHERE a.task_id = task.id)
  AND NOT EXISTS (SELECT 1 FROM task_event e
                  WHERE e.task_id = task.id AND e.kind IN ('done', 'canceled'));

CREATE TRIGGER task_round_rules_fixed BEFORE UPDATE ON task
WHEN NEW.round_rules IS NOT OLD.round_rules
BEGIN SELECT RAISE(ABORT, 'task.round_rules is fixed at creation'); END;
CREATE TRIGGER task_round_rules_insert_ok BEFORE INSERT ON task
BEGIN
    SELECT RAISE(ABORT, 'only a build or debug task has a round decider')
    WHERE NEW.round_rules = 'agent' AND NEW.kind NOT IN ('build', 'debug');
    SELECT RAISE(ABORT, 'only a doc or stack task has the hard cap alone')
    WHERE NEW.round_rules = 'cap' AND NEW.kind NOT IN ('doc', 'stack');
END;

-- One answer to one counted failure, named by its verdict's event. The latest row wins.
CREATE TABLE round_decision (
    id               INTEGER PRIMARY KEY,
    task_id          INTEGER NOT NULL REFERENCES task(id),
    scope            TEXT NOT NULL CHECK (scope IN ('plan_review', 'build')),
    decision         TEXT NOT NULL CHECK (decision IN ('retry', 'replan', 'ask_user')),
    decided_by       TEXT NOT NULL CHECK (decided_by IN ('agent', 'user')),
    actor            TEXT NOT NULL CHECK (length(actor) > 0),
    attempt_id       INTEGER REFERENCES attempt(id),
    plan_id          INTEGER REFERENCES plan(id),
    failure_event_id INTEGER NOT NULL REFERENCES task_event(id),
    lifetime_count   INTEGER NOT NULL CHECK (lifetime_count >= 0),
    reason           TEXT NOT NULL CHECK (length(reason) > 0),
    closed           TEXT,
    quote            TEXT,
    event_id         INTEGER NOT NULL REFERENCES task_event(id),
    decided_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    -- An agent decides only below the cap of 4; only the user decides past it.
    CHECK (decided_by = 'user' OR (attempt_id IS NOT NULL AND lifetime_count < 4)),
    CHECK (decided_by = 'agent' OR (attempt_id IS NULL AND decision != 'ask_user'))
);
CREATE INDEX round_decision_task ON round_decision(task_id);
CREATE UNIQUE INDEX round_decision_agent_once ON round_decision(task_id, failure_event_id)
    WHERE decided_by = 'agent';
CREATE TRIGGER round_decision_insert_ok BEFORE INSERT ON round_decision
WHEN NEW.decided_by = 'agent'
BEGIN
    SELECT RAISE(ABORT, 'an agent decision names a round_decider attempt of its task')
    WHERE NOT EXISTS (SELECT 1 FROM attempt
                      WHERE id = NEW.attempt_id AND task_id = NEW.task_id
                        AND role = 'round_decider');
END;
CREATE TRIGGER round_decision_no_update BEFORE UPDATE ON round_decision
BEGIN SELECT RAISE(ABORT, 'round_decision is append-only'); END;
CREATE TRIGGER round_decision_no_delete BEFORE DELETE ON round_decision
BEGIN SELECT RAISE(ABORT, 'round_decision is append-only'); END;
