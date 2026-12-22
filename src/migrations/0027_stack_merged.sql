-- A PR of a design stack that GitHub merged, whose work is on the fetched trunk (D-43). Later
-- assemblies leave the task out and a fix to merged work is a new task, so a row is never changed.
CREATE TABLE stack_merged (
    id         INTEGER PRIMARY KEY,
    stack_id   INTEGER NOT NULL REFERENCES stack(id),
    task_id    INTEGER NOT NULL REFERENCES task(id),
    pr_number  INTEGER NOT NULL CHECK (pr_number > 0),
    head_sha   TEXT NOT NULL CHECK (length(head_sha) >= 7),
    seen_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (stack_id, task_id)
);

CREATE TRIGGER stack_merged_insert_ok BEFORE INSERT ON stack_merged
BEGIN
    SELECT RAISE(ABORT, 'a merged PR belongs to a design stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack WHERE id = NEW.stack_id AND kind = 'design');
END;
CREATE TRIGGER stack_merged_no_update BEFORE UPDATE ON stack_merged
BEGIN SELECT RAISE(ABORT, 'stack_merged is append-only'); END;
CREATE TRIGGER stack_merged_no_delete BEFORE DELETE ON stack_merged
BEGIN SELECT RAISE(ABORT, 'stack_merged is append-only'); END;
