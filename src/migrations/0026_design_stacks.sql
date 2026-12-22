-- A design's tasks join its stack as they finish (D-42). `kind` picks the rules a stack follows:
-- `before` is every stack that exists at this upgrade, `by_hand` one made by `sr stack add`, and
-- `design` one that `sr task add --design` made. `design_task_id` is the oldest design doc task of
-- the design's chain, so a newer revision finds the same stack.
ALTER TABLE stack ADD COLUMN kind TEXT NOT NULL DEFAULT 'before'
    CHECK (kind IN ('before', 'by_hand', 'design'));
ALTER TABLE stack ADD COLUMN design_task_id INTEGER REFERENCES task(id);

CREATE TRIGGER stack_design_insert_ok BEFORE INSERT ON stack
BEGIN
    SELECT RAISE(ABORT, 'a design stack names its design doc task')
    WHERE NEW.kind = 'design' AND NEW.design_task_id IS NULL;
    SELECT RAISE(ABORT, 'only a design stack names a design doc task')
    WHERE NEW.kind <> 'design' AND NEW.design_task_id IS NOT NULL;
    SELECT RAISE(ABORT, 'a design stack names a design doc task of its own repo')
    WHERE NEW.kind = 'design'
      AND NOT EXISTS (SELECT 1 FROM task t
                      JOIN workspace tw ON tw.id = t.workspace_id
                      JOIN workspace sw ON sw.id = NEW.workspace_id
                      WHERE t.id = NEW.design_task_id AND t.design_doc = 1
                        AND tw.repo_id = sw.repo_id);
END;

-- The assembled commit a task started from, or last had merged in. `assembly` is NULL when the
-- commit belongs to no completed assembly.
CREATE TABLE stack_base (
    id         INTEGER PRIMARY KEY,
    stack_id   INTEGER NOT NULL REFERENCES stack(id),
    task_id    INTEGER NOT NULL REFERENCES task(id),
    commit_sha TEXT NOT NULL CHECK (length(commit_sha) >= 7),
    assembly   INTEGER,
    how        TEXT NOT NULL CHECK (how IN ('start', 'merged')),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    FOREIGN KEY (stack_id, assembly) REFERENCES stack_assembly(stack_id, n)
);
CREATE INDEX stack_base_task ON stack_base(task_id, id);

CREATE TRIGGER stack_base_insert_ok BEFORE INSERT ON stack_base
BEGIN
    SELECT RAISE(ABORT, 'a recorded base names a member of its stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack_member
                      WHERE stack_id = NEW.stack_id AND task_id = NEW.task_id);
    SELECT RAISE(ABORT, 'a recorded base belongs to a design stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack WHERE id = NEW.stack_id AND kind = 'design');
END;
CREATE TRIGGER stack_base_no_update BEFORE UPDATE ON stack_base
BEGIN SELECT RAISE(ABORT, 'stack_base is append-only'); END;
CREATE TRIGGER stack_base_no_delete BEFORE DELETE ON stack_base
BEGIN SELECT RAISE(ABORT, 'stack_base is append-only'); END;
