-- Every task's result, and then the whole design's, is checked against the design (D-37).
-- Rebuilds `attempt` (new role) and `task` (kind `check`), which needs foreign keys off;
-- db::apply handles that.

-- Triggers on other tables that read the rebuilt ones are dropped across the rebuild.
DROP TRIGGER stack_carrier_kind;
DROP TRIGGER stack_member_insert_ok;
DROP TRIGGER stack_member_update_ok;
DROP TRIGGER design_insert_ok;
DROP TRIGGER design_link_insert_ok;
DROP TRIGGER stack_send_back_insert_ok;
DROP TRIGGER round_decision_insert_ok;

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
                                    'plan_reviewer', 'round_decider',
                                    'design_checker')),
    plan_id          INTEGER REFERENCES plan(id),
    base_sha         TEXT,
    head_sha         TEXT,
    untracked_at_start TEXT,
    config_role      TEXT
                     CHECK (config_role IN ('planner', 'builder', 'reviewer', 're-review',
                                            'validator', 'adjudicator', 'plan-reviewer',
                                            'round-decider', 'design-checker')),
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
INSERT INTO attempt_new(
    id, task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path, started_at,
    orca_state, liveness, attention, observed_at, outcome, failed_stage, last_error, terminal,
    role, plan_id, base_sha, head_sha, untracked_at_start, config_role, model, effort, lean,
    doc_id, base_pin_sha, base_pin_ref, base_pin_local, base_pin_at, orca_run_id,
    decision_snapshot_id, base_pin_source)
SELECT
    id, task_id, orca_dispatch_id, orca_task_id, retry_of, agent, spec_path, started_at,
    orca_state, liveness, attention, observed_at, outcome, failed_stage, last_error, terminal,
    role, plan_id, base_sha, head_sha, untracked_at_start, config_role, model, effort, lean,
    doc_id, base_pin_sha, base_pin_ref, base_pin_local, base_pin_at, orca_run_id,
    decision_snapshot_id, base_pin_source
FROM attempt;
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
  OR NEW.base_pin_source IS NOT OLD.base_pin_source
  OR NEW.orca_run_id IS NOT OLD.orca_run_id
  OR NEW.decision_snapshot_id IS NOT OLD.decision_snapshot_id
  OR (OLD.orca_task_id IS NOT NULL AND NEW.orca_task_id IS NOT OLD.orca_task_id)
  OR (OLD.outcome IS NOT NULL AND NEW.outcome IS NOT OLD.outcome)
BEGIN SELECT RAISE(ABORT, 'attempt identity and outcome are append-only'); END;

CREATE TABLE task_new (
    id           INTEGER PRIMARY KEY,
    workspace_id INTEGER NOT NULL REFERENCES workspace(id),
    parent_id    INTEGER REFERENCES task(id),
    title        TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('build', 'debug', 'misc', 'doc', 'stack', 'check')),
    brief        TEXT NOT NULL DEFAULT '',
    worktree     TEXT UNIQUE,
    branch       TEXT,
    base         TEXT,
    pr_url       TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    legacy       INTEGER NOT NULL DEFAULT 0 CHECK (legacy IN (0, 1)),
    start_sha    TEXT,
    -- A doc task whose first revision gets one review before the user sees it.
    review       INTEGER NOT NULL DEFAULT 0 CHECK (review IN (0, 1)),
    orca_run_id  TEXT,
    target_dir   TEXT,
    target_root  TEXT,
    target_dev   INTEGER,
    target_ino   INTEGER,
    base_kind    TEXT NOT NULL DEFAULT 'remote' CHECK (base_kind IN ('remote', 'local')),
    base_task_id INTEGER REFERENCES task(id)
                 CHECK (base_task_id IS NULL OR base_kind = 'local'), plan_approval TEXT NOT NULL DEFAULT 'user'
    CHECK (plan_approval IN ('auto', 'user')), design_doc INTEGER NOT NULL DEFAULT 0
    CHECK (design_doc IN (0, 1)), revises_task_id INTEGER REFERENCES task(id), round_rules TEXT NOT NULL DEFAULT 'legacy'
    CHECK (round_rules IN ('legacy', 'cap', 'agent')),
    -- Whether the task's result is checked against its design before `ready` (D-37).
    result_check INTEGER NOT NULL DEFAULT 0 CHECK (result_check IN (0, 1)),
    CHECK (review = 0 OR kind = 'doc')
);
INSERT INTO task_new(
    id, workspace_id, parent_id, title, kind, brief, worktree, branch, base, pr_url,
    created_at, legacy, start_sha, review, orca_run_id, target_dir, target_root, target_dev,
    target_ino, base_kind, base_task_id, plan_approval, design_doc, revises_task_id,
    round_rules)
SELECT
    id, workspace_id, parent_id, title, kind, brief, worktree, branch, base, pr_url,
    created_at, legacy, start_sha, review, orca_run_id, target_dir, target_root, target_dev,
    target_ino, base_kind, base_task_id, plan_approval, design_doc, revises_task_id,
    round_rules
FROM task;
DROP TABLE task;
ALTER TABLE task_new RENAME TO task;
CREATE TRIGGER task_no_delete BEFORE DELETE ON task
BEGIN SELECT RAISE(ABORT, 'tasks are never deleted; cancel them'); END;
CREATE TRIGGER task_legacy_fixed BEFORE UPDATE ON task
WHEN NEW.legacy IS NOT OLD.legacy
BEGIN SELECT RAISE(ABORT, 'task.legacy is fixed at migration'); END;
CREATE TRIGGER task_review_fixed BEFORE UPDATE ON task
WHEN NEW.review IS NOT OLD.review
BEGIN SELECT RAISE(ABORT, 'task.review is fixed at creation'); END;
CREATE TRIGGER task_base_fixed BEFORE UPDATE ON task
WHEN OLD.start_sha IS NOT NULL
  AND (NEW.base IS NOT OLD.base
    OR NEW.base_kind IS NOT OLD.base_kind
    OR NEW.base_task_id IS NOT OLD.base_task_id)
BEGIN SELECT RAISE(ABORT, 'task base is fixed once the worktree exists'); END;
CREATE TRIGGER task_design_fixed BEFORE UPDATE ON task
WHEN NEW.design_doc IS NOT OLD.design_doc OR NEW.revises_task_id IS NOT OLD.revises_task_id
BEGIN SELECT RAISE(ABORT, 'task.design_doc and task.revises_task_id are fixed at creation'); END;
CREATE TRIGGER task_design_insert_ok BEFORE INSERT ON task
BEGIN
    SELECT RAISE(ABORT, 'only a build or debug task can be set to automatic plan approval')
    WHERE NEW.plan_approval = 'auto' AND NEW.kind NOT IN ('build', 'debug');
    SELECT RAISE(ABORT, 'only a doc task can be a design doc')
    WHERE NEW.design_doc = 1 AND NEW.kind != 'doc';
    SELECT RAISE(ABORT, 'a design doc can only revise another design doc')
    WHERE NEW.revises_task_id IS NOT NULL
      AND (NEW.design_doc = 0
           OR NOT EXISTS (SELECT 1 FROM task WHERE id = NEW.revises_task_id AND design_doc = 1));
END;
CREATE TRIGGER task_plan_approval_fixed BEFORE UPDATE ON task
WHEN NEW.plan_approval IS NOT OLD.plan_approval
BEGIN SELECT RAISE(ABORT, 'task.plan_approval is fixed at creation'); END;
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

CREATE TRIGGER stack_carrier_kind BEFORE INSERT ON stack
WHEN NOT EXISTS (SELECT 1 FROM task
                 WHERE id = NEW.carrier_task_id AND kind = 'stack'
                   AND workspace_id = NEW.workspace_id)
BEGIN SELECT RAISE(ABORT, 'a stack needs a stack task in its own workspace'); END;
CREATE TRIGGER stack_member_insert_ok BEFORE INSERT ON stack_member
BEGIN
    SELECT RAISE(ABORT, 'a stack or doc task cannot be a stack member')
    WHERE EXISTS (SELECT 1 FROM task WHERE id = NEW.task_id AND kind IN ('stack', 'doc'));
    SELECT RAISE(ABORT, 'a stack member must be in the stack''s workspace')
    WHERE NOT EXISTS (SELECT 1 FROM task t JOIN stack s ON s.workspace_id = t.workspace_id
                      WHERE t.id = NEW.task_id AND s.id = NEW.stack_id);
    SELECT RAISE(ABORT, 'a fix must name a layer member of the same stack')
    WHERE NEW.fixes_task_id IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM stack_member m
                      WHERE m.task_id = NEW.fixes_task_id AND m.stack_id = NEW.stack_id
                        AND m.position IS NOT NULL);
END;
CREATE TRIGGER stack_member_update_ok BEFORE UPDATE ON stack_member
BEGIN
    SELECT RAISE(ABORT, 'a stack or doc task cannot be a stack member')
    WHERE EXISTS (SELECT 1 FROM task WHERE id = NEW.task_id AND kind IN ('stack', 'doc'));
    SELECT RAISE(ABORT, 'a stack member must be in the stack''s workspace')
    WHERE NOT EXISTS (SELECT 1 FROM task t JOIN stack s ON s.workspace_id = t.workspace_id
                      WHERE t.id = NEW.task_id AND s.id = NEW.stack_id);
    SELECT RAISE(ABORT, 'a fix must name a layer member of the same stack')
    WHERE NEW.fixes_task_id IS NOT NULL
      AND NOT EXISTS (SELECT 1 FROM stack_member m
                      WHERE m.task_id = NEW.fixes_task_id AND m.stack_id = NEW.stack_id
                        AND m.position IS NOT NULL);
END;
CREATE TRIGGER design_insert_ok BEFORE INSERT ON design
BEGIN
    SELECT RAISE(ABORT, 'a doc design needs a revision of a design doc task')
    WHERE NEW.origin = 'doc'
      AND NOT EXISTS (SELECT 1 FROM doc d JOIN task t ON t.id = d.task_id
                      WHERE d.id = NEW.doc_id AND d.task_id = NEW.task_id AND t.design_doc = 1);
    SELECT RAISE(ABORT, 'a request design belongs to a build or debug task')
    WHERE NEW.origin = 'request'
      AND NOT EXISTS (SELECT 1 FROM task WHERE id = NEW.task_id AND kind IN ('build', 'debug'));
END;
CREATE TRIGGER design_link_insert_ok BEFORE INSERT ON design_link
BEGIN
    SELECT RAISE(ABORT, 'only a build or debug task links to a design')
    WHERE NOT EXISTS (SELECT 1 FROM task WHERE id = NEW.task_id AND kind IN ('build', 'debug'));
    SELECT RAISE(ABORT, 'a design doc revision must be approved before a task links to it')
    WHERE EXISTS (SELECT 1 FROM design WHERE id = NEW.design_id AND origin = 'doc')
      AND NOT EXISTS (SELECT 1 FROM design d JOIN doc_decision x ON x.doc_id = d.doc_id
                      WHERE d.id = NEW.design_id AND x.decision = 'approved');
    SELECT RAISE(ABORT, 'a request design links only to its own task')
    WHERE EXISTS (SELECT 1 FROM design WHERE id = NEW.design_id AND origin = 'request'
                                         AND task_id != NEW.task_id);
END;
CREATE TRIGGER stack_send_back_insert_ok BEFORE INSERT ON stack_send_back
BEGIN
    SELECT RAISE(ABORT, 'a send-back names a member of its stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack_member
                      WHERE stack_id = NEW.stack_id AND task_id = NEW.task_id);
    SELECT RAISE(ABORT, 'a send-back names an attempt of its task')
    WHERE NOT EXISTS (SELECT 1 FROM attempt WHERE id = NEW.attempt_id AND task_id = NEW.task_id);
END;
CREATE TRIGGER round_decision_insert_ok BEFORE INSERT ON round_decision
WHEN NEW.decided_by = 'agent'
BEGIN
    SELECT RAISE(ABORT, 'an agent decision names a round_decider attempt of its task')
    WHERE NOT EXISTS (SELECT 1 FROM attempt
                      WHERE id = NEW.attempt_id AND task_id = NEW.task_id
                        AND role = 'round_decider');
END;

-- Open, design-linked build and debug tasks that have not started get the check; started ones
-- keep the old flow.
UPDATE task SET result_check = 1
WHERE kind IN ('build', 'debug') AND legacy = 0 AND worktree IS NULL
  AND EXISTS (SELECT 1 FROM design_link l WHERE l.task_id = task.id)
  AND NOT EXISTS (SELECT 1 FROM attempt a WHERE a.task_id = task.id)
  AND NOT EXISTS (SELECT 1 FROM task_event e
                  WHERE e.task_id = task.id AND e.kind IN ('done', 'canceled'));

CREATE TRIGGER task_result_check_fixed BEFORE UPDATE ON task
WHEN NEW.result_check IS NOT OLD.result_check
BEGIN SELECT RAISE(ABORT, 'task.result_check is fixed at creation'); END;
CREATE TRIGGER task_result_check_insert_ok BEFORE INSERT ON task
BEGIN
    SELECT RAISE(ABORT, 'only a build or debug task has a design check')
    WHERE NEW.result_check = 1 AND NEW.kind NOT IN ('build', 'debug');
END;

-- One report from a design checker: on a build or debug task (`task`), or on a whole design,
-- written under its check task (`design`).
CREATE TABLE design_check (
    id          INTEGER PRIMARY KEY,
    task_id     INTEGER NOT NULL REFERENCES task(id),
    scope       TEXT NOT NULL CHECK (scope IN ('task', 'design')),
    design_id   INTEGER NOT NULL REFERENCES design(id),
    attempt_id  INTEGER NOT NULL UNIQUE REFERENCES attempt(id),
    result      TEXT NOT NULL CHECK (result IN ('met', 'unmet')),
    head_sha    TEXT NOT NULL,
    body        TEXT NOT NULL CHECK (json_valid(body)),
    event_id    INTEGER NOT NULL REFERENCES task_event(id),
    submitted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX design_check_task ON design_check(task_id);

-- One row per "done" item judged; sr writes the `uncovered` ones itself.
CREATE TABLE design_check_item (
    check_id INTEGER NOT NULL REFERENCES design_check(id),
    n        INTEGER NOT NULL CHECK (n >= 1),
    status   TEXT NOT NULL CHECK (status IN ('met', 'not_met', 'uncovered')),
    reason   TEXT NOT NULL CHECK (length(reason) > 0),
    evidence TEXT NOT NULL CHECK (json_valid(evidence)),
    -- The task the rest of the item is left to.
    left_to  INTEGER REFERENCES task(id),
    PRIMARY KEY (check_id, n)
);

-- A command a design checker reran at the commit it judges.
CREATE TABLE check_rerun (
    id            INTEGER PRIMARY KEY,
    task_id       INTEGER NOT NULL REFERENCES task(id),
    attempt_id    INTEGER NOT NULL REFERENCES attempt(id),
    n             INTEGER NOT NULL CHECK (n >= 1),
    sha           TEXT NOT NULL,
    command       TEXT NOT NULL,
    exit_status   INTEGER,
    timed_out     INTEGER NOT NULL CHECK (timed_out IN (0, 1)),
    duration_ms   INTEGER NOT NULL,
    excerpt       TEXT NOT NULL,
    output_sha256 TEXT NOT NULL,
    ran_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX check_rerun_attempt ON check_rerun(attempt_id);

-- The first time sr saw a task's work on the trunk, or the user's word that it is there.
CREATE TABLE task_landing (
    task_id     INTEGER PRIMARY KEY REFERENCES task(id),
    how         TEXT NOT NULL CHECK (how IN ('content', 'pr', 'user')),
    -- The trunk commit it was seen on.
    commit_sha  TEXT,
    detail      TEXT NOT NULL,
    actor       TEXT NOT NULL,
    recorded_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TRIGGER design_check_no_update BEFORE UPDATE ON design_check
BEGIN SELECT RAISE(ABORT, 'design_check is append-only'); END;
CREATE TRIGGER design_check_no_delete BEFORE DELETE ON design_check
BEGIN SELECT RAISE(ABORT, 'design_check is append-only'); END;
CREATE TRIGGER design_check_item_no_update BEFORE UPDATE ON design_check_item
BEGIN SELECT RAISE(ABORT, 'design_check_item is append-only'); END;
CREATE TRIGGER design_check_item_no_delete BEFORE DELETE ON design_check_item
BEGIN SELECT RAISE(ABORT, 'design_check_item is append-only'); END;
CREATE TRIGGER check_rerun_no_update BEFORE UPDATE ON check_rerun
BEGIN SELECT RAISE(ABORT, 'check_rerun is append-only'); END;
CREATE TRIGGER check_rerun_no_delete BEFORE DELETE ON check_rerun
BEGIN SELECT RAISE(ABORT, 'check_rerun is append-only'); END;
CREATE TRIGGER task_landing_no_update BEFORE UPDATE ON task_landing
BEGIN SELECT RAISE(ABORT, 'task_landing is append-only'); END;
CREATE TRIGGER task_landing_no_delete BEFORE DELETE ON task_landing
BEGIN SELECT RAISE(ABORT, 'task_landing is append-only'); END;
CREATE TRIGGER design_check_insert_ok BEFORE INSERT ON design_check
BEGIN
    SELECT RAISE(ABORT, 'a design check names a design_checker attempt of its task')
    WHERE NOT EXISTS (SELECT 1 FROM attempt
                      WHERE id = NEW.attempt_id AND task_id = NEW.task_id
                        AND role = 'design_checker');
END;
