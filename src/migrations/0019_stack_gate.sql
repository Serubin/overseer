-- The repo gate: commands the stack task's validator runs on the top layer of an assembled stack.
ALTER TABLE repo ADD COLUMN gate TEXT
    CHECK (gate IS NULL OR length(gate) BETWEEN 1 AND 16384);

-- Where each synthetic gate plan's command text came from: the repo setting or a --gate-file.
CREATE TABLE stack_gate (
    id         INTEGER PRIMARY KEY,
    stack_id   INTEGER NOT NULL REFERENCES stack(id),
    plan_id    INTEGER NOT NULL UNIQUE REFERENCES plan(id),
    source     TEXT NOT NULL CHECK (source IN ('repo', 'file')),
    commands   TEXT NOT NULL CHECK (length(commands) BETWEEN 1 AND 16384),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TRIGGER stack_gate_insert_ok BEFORE INSERT ON stack_gate
WHEN NOT EXISTS (SELECT 1 FROM plan p JOIN stack s ON s.carrier_task_id = p.task_id
                 WHERE p.id = NEW.plan_id AND s.id = NEW.stack_id)
BEGIN SELECT RAISE(ABORT, 'a gate plan belongs to its stack''s stack task'); END;
CREATE TRIGGER stack_gate_no_update BEFORE UPDATE ON stack_gate
BEGIN SELECT RAISE(ABORT, 'stack_gate is append-only'); END;
CREATE TRIGGER stack_gate_no_delete BEFORE DELETE ON stack_gate
BEGIN SELECT RAISE(ABORT, 'stack_gate is append-only'); END;
