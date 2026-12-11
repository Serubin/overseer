-- Stack send-backs: a coordinator's note (and an optional gate or assembly report) that sent a
-- stack member back to its builder. The attempt is the builder fix round it started.

-- `task_id` references `task`, not `stack_member`: a canceled member's row is deleted.
CREATE TABLE stack_send_back (
    id         INTEGER PRIMARY KEY,
    stack_id   INTEGER NOT NULL REFERENCES stack(id),
    task_id    INTEGER NOT NULL REFERENCES task(id),
    attempt_id INTEGER NOT NULL REFERENCES attempt(id),
    note       TEXT NOT NULL CHECK (length(note) BETWEEN 1 AND 65536),
    report     TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX stack_send_back_task ON stack_send_back(task_id, id);

CREATE TRIGGER stack_send_back_insert_ok BEFORE INSERT ON stack_send_back
BEGIN
    SELECT RAISE(ABORT, 'a send-back names a member of its stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack_member
                      WHERE stack_id = NEW.stack_id AND task_id = NEW.task_id);
    SELECT RAISE(ABORT, 'a send-back names an attempt of its task')
    WHERE NOT EXISTS (SELECT 1 FROM attempt WHERE id = NEW.attempt_id AND task_id = NEW.task_id);
END;
CREATE TRIGGER stack_send_back_no_update BEFORE UPDATE ON stack_send_back
BEGIN SELECT RAISE(ABORT, 'stack_send_back is append-only'); END;
CREATE TRIGGER stack_send_back_no_delete BEFORE DELETE ON stack_send_back
BEGIN SELECT RAISE(ABORT, 'stack_send_back is append-only'); END;
