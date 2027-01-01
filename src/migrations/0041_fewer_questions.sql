-- sr decides more without the user (D-74): a round decider decides up to 8 failures and may
-- approve a plan, and the Director may allow a round.
-- Rebuilds the table, which needs foreign keys off; db::migrate handles that.

CREATE TABLE round_decision_new (
    id               INTEGER PRIMARY KEY,
    task_id          INTEGER NOT NULL REFERENCES task(id),
    scope            TEXT NOT NULL CHECK (scope IN ('plan_review', 'build')),
    decision         TEXT NOT NULL
                     CHECK (decision IN ('retry', 'replan', 'ask_user', 'approve_plan')),
    -- `sr`: the Director, in place of the user.
    decided_by       TEXT NOT NULL CHECK (decided_by IN ('agent', 'user', 'sr')),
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
    -- An agent decides only below the limit of 8.
    CHECK (decided_by != 'agent' OR (attempt_id IS NOT NULL AND lifetime_count < 8)),
    CHECK (decided_by = 'agent' OR (attempt_id IS NULL AND decision IN ('retry', 'replan'))),
    CHECK (decision != 'approve_plan' OR scope = 'plan_review')
);
INSERT INTO round_decision_new(id, task_id, scope, decision, decided_by, actor, attempt_id,
                               plan_id, failure_event_id, lifetime_count, reason, closed, quote,
                               event_id, decided_at)
SELECT id, task_id, scope, decision, decided_by, actor, attempt_id, plan_id, failure_event_id,
       lifetime_count, reason, closed, quote, event_id, decided_at FROM round_decision;
DROP TABLE round_decision;
ALTER TABLE round_decision_new RENAME TO round_decision;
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
