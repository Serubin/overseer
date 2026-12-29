-- Prompt tests (D-65): one planner change tried on half of new build and debug tasks, split at
-- random in pairs per repo. A worker never reads these tables through sr.
CREATE TABLE prompt_test (
    id                INTEGER PRIMARY KEY,
    change            TEXT NOT NULL CHECK (change IN ('prove-claims', 'tests-can-fail', 'effort-high')),
    measure           TEXT NOT NULL CHECK (measure IN ('all-findings', 'marked-findings')),
    size              INTEGER NOT NULL CHECK (size BETWEEN 1 AND 500),
    if_better         TEXT NOT NULL CHECK (length(trim(if_better)) > 0),
    if_no_difference  TEXT NOT NULL CHECK (length(trim(if_no_difference)) > 0),
    if_worse          TEXT NOT NULL CHECK (length(trim(if_worse)) > 0),
    digest            TEXT NOT NULL CHECK (length(digest) = 64),
    proposed_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    approved_at       TEXT,
    approved_session  TEXT,
    started_at        TEXT,
    stopped_at        TEXT,
    stop_reason       TEXT
);

CREATE TRIGGER prompt_test_no_delete BEFORE DELETE ON prompt_test
BEGIN SELECT RAISE(ABORT, 'prompt_test is append-only'); END;

CREATE TRIGGER prompt_test_proposal_fixed BEFORE UPDATE ON prompt_test
WHEN NEW.id IS NOT OLD.id OR NEW.change IS NOT OLD.change OR NEW.measure IS NOT OLD.measure
  OR NEW.size IS NOT OLD.size OR NEW.if_better IS NOT OLD.if_better
  OR NEW.if_no_difference IS NOT OLD.if_no_difference OR NEW.if_worse IS NOT OLD.if_worse
  OR NEW.digest IS NOT OLD.digest OR NEW.proposed_at IS NOT OLD.proposed_at
BEGIN SELECT RAISE(ABORT, 'a prompt test proposal is fixed'); END;

-- Each state column goes from NULL to a value once.
CREATE TRIGGER prompt_test_state_once BEFORE UPDATE ON prompt_test
WHEN (OLD.approved_at IS NOT NULL
        AND (NEW.approved_at IS NOT OLD.approved_at OR NEW.approved_session IS NOT OLD.approved_session))
  OR (OLD.started_at IS NOT NULL AND NEW.started_at IS NOT OLD.started_at)
  OR (OLD.stopped_at IS NOT NULL
        AND (NEW.stopped_at IS NOT OLD.stopped_at OR NEW.stop_reason IS NOT OLD.stop_reason))
BEGIN SELECT RAISE(ABORT, 'a prompt test state is set once'); END;

CREATE TRIGGER prompt_test_start_needs_approval BEFORE UPDATE ON prompt_test
WHEN NEW.started_at IS NOT NULL AND NEW.approved_at IS NULL
BEGIN SELECT RAISE(ABORT, 'a prompt test starts only after the user approved it'); END;

CREATE TRIGGER prompt_test_stop_needs_start BEFORE UPDATE ON prompt_test
WHEN NEW.stopped_at IS NOT NULL AND (NEW.started_at IS NULL OR NEW.stop_reason IS NULL)
BEGIN SELECT RAISE(ABORT, 'only a started prompt test stops, with a reason'); END;

CREATE TRIGGER prompt_test_one_open BEFORE UPDATE ON prompt_test
WHEN NEW.started_at IS NOT NULL AND OLD.started_at IS NULL
  AND EXISTS (SELECT 1 FROM prompt_test o
              WHERE o.id != NEW.id AND o.started_at IS NOT NULL AND o.stopped_at IS NULL)
BEGIN SELECT RAISE(ABORT, 'another prompt test is open'); END;

-- No rows: the test covers every repo, including repos in no project.
CREATE TABLE prompt_test_project (
    test_id    INTEGER NOT NULL REFERENCES prompt_test(id),
    project_id INTEGER NOT NULL REFERENCES project(id),
    PRIMARY KEY (test_id, project_id)
);

CREATE TRIGGER prompt_test_project_no_update BEFORE UPDATE ON prompt_test_project
BEGIN SELECT RAISE(ABORT, 'prompt_test_project is append-only'); END;
CREATE TRIGGER prompt_test_project_no_delete BEFORE DELETE ON prompt_test_project
BEGIN SELECT RAISE(ABORT, 'prompt_test_project is append-only'); END;
CREATE TRIGGER prompt_test_project_before_start BEFORE INSERT ON prompt_test_project
WHEN EXISTS (SELECT 1 FROM prompt_test WHERE id = NEW.test_id AND started_at IS NOT NULL)
BEGIN SELECT RAISE(ABORT, 'a started prompt test keeps its projects'); END;

-- The group of a task, fixed when the task is made.
CREATE TABLE prompt_test_task (
    task_id     INTEGER PRIMARY KEY REFERENCES task(id),
    test_id     INTEGER NOT NULL REFERENCES prompt_test(id),
    repo_id     INTEGER NOT NULL REFERENCES repo(id),
    pair_no     INTEGER NOT NULL CHECK (pair_no >= 0),
    arm         TEXT NOT NULL CHECK (arm IN ('today', 'changed')),
    assigned_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (test_id, repo_id, pair_no, arm)
);

CREATE TRIGGER prompt_test_task_no_update BEFORE UPDATE ON prompt_test_task
BEGIN SELECT RAISE(ABORT, 'a task keeps its prompt test group'); END;
CREATE TRIGGER prompt_test_task_no_delete BEFORE DELETE ON prompt_test_task
BEGIN SELECT RAISE(ABORT, 'a task keeps its prompt test group'); END;
CREATE TRIGGER prompt_test_task_insert_ok BEFORE INSERT ON prompt_test_task
BEGIN
    SELECT RAISE(ABORT, 'a group is set before the task has any attempt')
    WHERE EXISTS (SELECT 1 FROM attempt WHERE task_id = NEW.task_id);
    SELECT RAISE(ABORT, 'only a build or debug task joins a prompt test')
    WHERE NOT EXISTS (SELECT 1 FROM task WHERE id = NEW.task_id AND kind IN ('build', 'debug'));
    SELECT RAISE(ABORT, 'the prompt test is not open')
    WHERE NOT EXISTS (SELECT 1 FROM prompt_test
                      WHERE id = NEW.test_id AND started_at IS NOT NULL AND stopped_at IS NULL);
    SELECT RAISE(ABORT, 'the repo is not the task''s repo')
    WHERE NOT EXISTS (SELECT 1 FROM task t JOIN workspace w ON w.id = t.workspace_id
                      WHERE t.id = NEW.task_id AND w.repo_id = NEW.repo_id);
END;

-- A changed-group planner run that did not get its change.
CREATE TABLE prompt_test_skip (
    id      INTEGER PRIMARY KEY,
    task_id INTEGER NOT NULL REFERENCES task(id),
    test_id INTEGER NOT NULL REFERENCES prompt_test(id),
    reason  TEXT NOT NULL,
    at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE TRIGGER prompt_test_skip_no_update BEFORE UPDATE ON prompt_test_skip
BEGIN SELECT RAISE(ABORT, 'prompt_test_skip is append-only'); END;
CREATE TRIGGER prompt_test_skip_no_delete BEFORE DELETE ON prompt_test_skip
BEGIN SELECT RAISE(ABORT, 'prompt_test_skip is append-only'); END;
