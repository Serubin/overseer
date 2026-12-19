-- Automatic plan approval and interrupts (D-35). Additive apart from the flow of started tasks.

-- `attempt_id` is who raised it (NULL: sr); a plan decision answers one with a `plan_id`.
CREATE TABLE interrupt (
    id         INTEGER PRIMARY KEY,
    task_id    INTEGER NOT NULL REFERENCES task(id),
    rule       TEXT NOT NULL
               CHECK (rule IN ('design', 'credentials', 'hard_to_undo', 'only_user')),
    why        TEXT NOT NULL CHECK (length(why) > 0),
    attempt_id INTEGER REFERENCES attempt(id),
    plan_id    INTEGER REFERENCES plan(id),
    raised_by  TEXT NOT NULL,
    wait_id    INTEGER NOT NULL REFERENCES wait(id),
    event_id   INTEGER NOT NULL REFERENCES task_event(id),
    raised_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX interrupt_task ON interrupt(task_id);

CREATE TABLE interrupt_answer (
    interrupt_id INTEGER PRIMARY KEY REFERENCES interrupt(id),
    answer       TEXT NOT NULL CHECK (length(answer) > 0),
    actor        TEXT NOT NULL,
    event_id     INTEGER NOT NULL REFERENCES task_event(id),
    answered_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TRIGGER interrupt_no_update BEFORE UPDATE ON interrupt
BEGIN SELECT RAISE(ABORT, 'interrupt is append-only'); END;
CREATE TRIGGER interrupt_no_delete BEFORE DELETE ON interrupt
BEGIN SELECT RAISE(ABORT, 'interrupt is append-only'); END;
CREATE TRIGGER interrupt_answer_no_update BEFORE UPDATE ON interrupt_answer
BEGIN SELECT RAISE(ABORT, 'interrupt_answer is append-only'); END;
CREATE TRIGGER interrupt_answer_no_delete BEFORE DELETE ON interrupt_answer
BEGIN SELECT RAISE(ABORT, 'interrupt_answer is append-only'); END;

-- Tasks already under way keep the user's plan approval.
CREATE TEMP TABLE started_auto AS
    SELECT t.id FROM task t
    WHERE t.plan_approval = 'auto'
      AND (t.worktree IS NOT NULL OR EXISTS (SELECT 1 FROM attempt a WHERE a.task_id = t.id))
      AND NOT EXISTS (SELECT 1 FROM task_event e
                      WHERE e.task_id = t.id AND e.kind IN ('done', 'canceled'));
INSERT INTO task_event(task_id, kind, actor, body)
    SELECT id, 'plan_approval_kept', 'sr',
           'already started when automatic plan approval arrived: the user approves its plans'
    FROM started_auto;
DROP TRIGGER task_plan_approval_fixed;
UPDATE task SET plan_approval = 'user' WHERE id IN (SELECT id FROM started_auto);
CREATE TRIGGER task_plan_approval_fixed BEFORE UPDATE ON task
WHEN NEW.plan_approval IS NOT OLD.plan_approval
BEGIN SELECT RAISE(ABORT, 'task.plan_approval is fixed at creation'); END;
DROP TABLE started_auto;
