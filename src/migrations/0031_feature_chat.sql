-- Feature chats (D-48): a chat that runs one design's tasks. It holds an Orca run of its own, and
-- the design's tasks are bound to it (D-20), so every reader of the task's run reaches it.
CREATE TABLE feature_chat (
    id             INTEGER PRIMARY KEY,
    -- The oldest design doc task of the design's chain, as `stack.design_task_id` names it.
    design_task_id INTEGER NOT NULL REFERENCES task(id),
    workspace_id   INTEGER NOT NULL REFERENCES workspace(id),
    label          TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 40),
    -- NULL until a chat claims the role.
    orca_run_id    TEXT,
    -- NULL when the chat sits beside the Director.
    worktree       TEXT,
    -- The commit a feature worktree was made at.
    start_sha      TEXT,
    opened_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    closed_at      TEXT,
    closed_how     TEXT CHECK (closed_how IN ('design_closed', 'taken_back')),
    CHECK ((closed_at IS NULL) = (closed_how IS NULL)),
    CHECK ((worktree IS NULL) = (start_sha IS NULL))
);
CREATE UNIQUE INDEX feature_chat_one_open ON feature_chat(design_task_id) WHERE closed_at IS NULL;
CREATE INDEX feature_chat_run ON feature_chat(orca_run_id);

CREATE TRIGGER feature_chat_insert_ok BEFORE INSERT ON feature_chat
BEGIN
    SELECT RAISE(ABORT, 'a feature chat belongs to the first design doc task of its workspace''s repo')
    WHERE NOT EXISTS (
        SELECT 1 FROM task t
        JOIN workspace tw ON tw.id = t.workspace_id
        JOIN workspace fw ON fw.id = NEW.workspace_id
        WHERE t.id = NEW.design_task_id AND t.design_doc = 1 AND t.revises_task_id IS NULL
          AND tw.repo_id = fw.repo_id);
    SELECT RAISE(ABORT, 'a feature worktree lies inside its repo')
    WHERE NEW.worktree IS NOT NULL
      AND (instr(NEW.worktree, '/../') > 0
           OR NOT EXISTS (SELECT 1 FROM workspace w JOIN repo r ON r.id = w.repo_id
                          WHERE w.id = NEW.workspace_id
                            AND substr(NEW.worktree, 1, length(r.path) + 1) = r.path || '/'));
END;
CREATE TRIGGER feature_chat_fixed BEFORE UPDATE OF design_task_id, workspace_id, label, worktree,
    start_sha, opened_at ON feature_chat
BEGIN SELECT RAISE(ABORT, 'a feature chat''s design, label and worktree are fixed'); END;
CREATE TRIGGER feature_chat_no_delete BEFORE DELETE ON feature_chat
BEGIN SELECT RAISE(ABORT, 'feature chats are never deleted'); END;

-- Rebuilds `role_claim` so a claim can be a feature chat's; the rows are copied as they are.
CREATE TABLE role_claim_new (
    id              INTEGER PRIMARY KEY,
    role            TEXT NOT NULL CHECK (role IN ('director', 'chief-of-staff', 'feature')),
    project_id      INTEGER REFERENCES project(id),
    workspace_id    INTEGER REFERENCES workspace(id),
    run             TEXT NOT NULL,
    previous_run    TEXT,
    how             TEXT NOT NULL
                    CHECK (how IN ('held', 'adopted', 'took-over', 'replaced-forgotten', 'created')),
    at              TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    feature_chat_id INTEGER REFERENCES feature_chat(id),
    CHECK ((role = 'feature') = (feature_chat_id IS NOT NULL))
);
INSERT INTO role_claim_new(id, role, project_id, workspace_id, run, previous_run, how, at)
SELECT id, role, project_id, workspace_id, run, previous_run, how, at FROM role_claim;
DROP TABLE role_claim;
ALTER TABLE role_claim_new RENAME TO role_claim;
CREATE INDEX role_claim_role ON role_claim(role, workspace_id, id);
CREATE INDEX role_claim_feature ON role_claim(feature_chat_id, id);
