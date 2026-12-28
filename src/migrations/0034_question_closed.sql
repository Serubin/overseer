-- A question is open, answered or closed, never two of them (D-63). Closing records who, when
-- and why, so history never shows an answer nobody gave.
ALTER TABLE question ADD COLUMN closed_at TEXT;
ALTER TABLE question ADD COLUMN closed_by TEXT;
ALTER TABLE question ADD COLUMN closed_reason TEXT;

DROP TRIGGER question_answer_once;
CREATE TRIGGER question_settle_once BEFORE UPDATE ON question
WHEN OLD.answer IS NOT NULL
  OR OLD.closed_at IS NOT NULL
  OR NOT (
    (NEW.answer IS NOT NULL
      AND NEW.answered_at IS NOT NULL
      AND NEW.closed_at IS NULL
      AND NEW.closed_by IS NULL
      AND NEW.closed_reason IS NULL)
    OR
    (NEW.answer IS NULL
      AND NEW.answered_at IS NULL
      AND NEW.answered_by IS NULL
      AND NEW.closed_at IS NOT NULL
      AND NEW.closed_by IS NOT NULL
      AND coalesce(length(trim(NEW.closed_reason)), 0) > 0)
  )
  OR NEW.id IS NOT OLD.id
  OR NEW.task_id IS NOT OLD.task_id
  OR NEW.attempt_id IS NOT OLD.attempt_id
  OR NEW.orca_message_id IS NOT OLD.orca_message_id
  OR NEW.kind IS NOT OLD.kind
  OR NEW.text IS NOT OLD.text
  OR NEW.options IS NOT OLD.options
  OR NEW.stake IS NOT OLD.stake
  OR NEW.recommendation IS NOT OLD.recommendation
  OR NEW.cost_of_waiting IS NOT OLD.cost_of_waiting
  OR NEW.technical IS NOT OLD.technical
  OR NEW.asked_at IS NOT OLD.asked_at
BEGIN SELECT RAISE(ABORT, 'question is append-only except for answering or closing once'); END;

-- Questions still open on a task that already closed can never be answered: close them. Each
-- open wait of such a question closes with its own event, found again by its unique body.
INSERT INTO task_event(task_id, attempt_id, kind, actor, body)
SELECT q.task_id, q.attempt_id, 'question_closed', 'sr',
       'Q-' || q.id || ' closed: T-' || q.task_id || ' was already ' ||
       (SELECT e.kind FROM task_event e
        WHERE e.task_id = q.task_id AND e.kind IN ('done', 'canceled')
        ORDER BY e.id DESC LIMIT 1) ||
       coalesce((SELECT group_concat(char(10) || 'N-' || n.id ||
                                     ' held the user''s answer, not relayed: ' ||
                                     coalesce(n.decision_text, ''), '')
                 FROM needs_you n
                 WHERE n.task_id = q.task_id AND n.kind = 'question' AND n.ref_id = q.id
                   AND n.decision = 'answer' AND n.decision_via = 'chief'
                   AND n.acted_at IS NULL), '')
FROM question q
WHERE q.answer IS NULL AND q.closed_at IS NULL
  AND EXISTS (SELECT 1 FROM task_event e
              WHERE e.task_id = q.task_id AND e.kind IN ('done', 'canceled'))
ORDER BY q.id;

INSERT INTO task_event(task_id, attempt_id, kind, actor, body)
SELECT q.task_id, q.attempt_id, 'wait_closed', 'sr', 'user_input: Q-' || q.id || ' closed'
FROM question q
WHERE q.answer IS NULL AND q.closed_at IS NULL
  AND EXISTS (SELECT 1 FROM task_event e
              WHERE e.task_id = q.task_id AND e.kind IN ('done', 'canceled'))
  AND EXISTS (SELECT 1 FROM wait w WHERE w.question_id = q.id AND w.closed_at IS NULL)
ORDER BY q.id;

UPDATE wait
SET closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
    closed_event_id = (SELECT max(e.id) FROM task_event e
                       WHERE e.task_id = wait.task_id AND e.kind = 'wait_closed'
                         AND e.body = 'user_input: Q-' || wait.question_id || ' closed')
WHERE closed_at IS NULL
  AND question_id IN (SELECT q.id FROM question q
                      WHERE q.answer IS NULL AND q.closed_at IS NULL
                        AND EXISTS (SELECT 1 FROM task_event e
                                    WHERE e.task_id = q.task_id
                                      AND e.kind IN ('done', 'canceled')));

UPDATE question
SET closed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
    closed_by = 'sr',
    closed_reason = 'T-' || task_id || ' was already ' ||
                    (SELECT e.kind FROM task_event e
                     WHERE e.task_id = question.task_id AND e.kind IN ('done', 'canceled')
                     ORDER BY e.id DESC LIMIT 1)
WHERE answer IS NULL AND closed_at IS NULL
  AND EXISTS (SELECT 1 FROM task_event e
              WHERE e.task_id = question.task_id AND e.kind IN ('done', 'canceled'));
