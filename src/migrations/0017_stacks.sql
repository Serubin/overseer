-- Stacks: ordered, named groups of tasks, plus the stack task (kind 'stack') that carries them.
-- Rebuilds `task` to admit the new kind, which needs foreign keys off; db::apply handles that.

-- SQLite cannot alter a CHECK, so `task` is rebuilt by the procedure of 0008. Every column and
-- constraint is copied; only the kind CHECK changes.
CREATE TABLE task_new (
    id           INTEGER PRIMARY KEY,
    workspace_id INTEGER NOT NULL REFERENCES workspace(id),
    parent_id    INTEGER REFERENCES task(id),
    title        TEXT NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('build', 'debug', 'misc', 'doc', 'stack')),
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
                 CHECK (base_task_id IS NULL OR base_kind = 'local'),
    CHECK (review = 0 OR kind = 'doc')
);
INSERT INTO task_new(id, workspace_id, parent_id, title, kind, brief, worktree, branch, base,
                     pr_url, created_at, legacy, start_sha, review, orca_run_id, target_dir,
                     target_root, target_dev, target_ino, base_kind, base_task_id)
SELECT id, workspace_id, parent_id, title, kind, brief, worktree, branch, base,
       pr_url, created_at, legacy, start_sha, review, orca_run_id, target_dir,
       target_root, target_dev, target_ino, base_kind, base_task_id FROM task;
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

-- A stack: unique by name per workspace; the stack id also goes into layer branch names.
CREATE TABLE stack (
    id              INTEGER PRIMARY KEY,
    workspace_id    INTEGER NOT NULL REFERENCES workspace(id),
    name            TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 40
                                         AND name GLOB '[a-z0-9]*'
                                         AND name NOT GLOB '*[^a-z0-9-]*'),
    trunk           TEXT NOT NULL,
    carrier_task_id INTEGER NOT NULL UNIQUE REFERENCES task(id),
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (workspace_id, name)
);

-- A layer member has a position and no fixes_task_id; a fix member is the reverse.
CREATE TABLE stack_member (
    stack_id      INTEGER NOT NULL REFERENCES stack(id),
    task_id       INTEGER NOT NULL UNIQUE REFERENCES task(id),
    position      INTEGER CHECK (position IS NULL OR position >= 1),
    fixes_task_id INTEGER REFERENCES stack_member(task_id) DEFERRABLE INITIALLY DEFERRED,
    seq           INTEGER CHECK (seq IS NULL OR seq >= 1),
    CHECK ((position IS NULL) = (fixes_task_id IS NOT NULL)),
    CHECK ((seq IS NULL) = (fixes_task_id IS NULL)),
    UNIQUE (stack_id, position),
    UNIQUE (fixes_task_id, seq)
);

-- One row per assembly attempt (written by assembly, a later change).
CREATE TABLE stack_assembly (
    stack_id   INTEGER NOT NULL REFERENCES stack(id),
    n          INTEGER NOT NULL CHECK (n >= 1),
    state      TEXT NOT NULL CHECK (state IN ('pending', 'complete', 'abandoned')),
    trunk_sha  TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (stack_id, n)
);

CREATE TABLE stack_layer (
    stack_id    INTEGER NOT NULL,
    assembly    INTEGER NOT NULL,
    position    INTEGER NOT NULL CHECK (position >= 1),
    task_id     INTEGER NOT NULL REFERENCES task(id),
    branch      TEXT NOT NULL,
    sha         TEXT NOT NULL,
    tree        TEXT NOT NULL,
    source_tip  TEXT NOT NULL,
    merge_base  TEXT NOT NULL,
    PRIMARY KEY (stack_id, assembly, position),
    FOREIGN KEY (stack_id, assembly) REFERENCES stack_assembly(stack_id, n)
);

-- One row per approved push plan; the result columns go from NULL to a value once each.
CREATE TABLE stack_push (
    id                 INTEGER PRIMARY KEY,
    stack_id           INTEGER NOT NULL,
    assembly           INTEGER NOT NULL,
    plan_sha256        TEXT NOT NULL,
    approved_by        TEXT NOT NULL,
    approved_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    branches_pushed_at TEXT,
    pushed_shas        TEXT CHECK (pushed_shas IS NULL OR json_valid(pushed_shas)),
    pr_numbers         TEXT CHECK (pr_numbers IS NULL OR json_valid(pr_numbers)),
    gh_stack_number    INTEGER,
    FOREIGN KEY (stack_id, assembly) REFERENCES stack_assembly(stack_id, n)
);

CREATE TRIGGER stack_no_delete BEFORE DELETE ON stack
BEGIN SELECT RAISE(ABORT, 'stacks are never deleted; cancel the stack task'); END;
CREATE TRIGGER stack_no_update BEFORE UPDATE ON stack
BEGIN SELECT RAISE(ABORT, 'stack is fixed once created'); END;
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

CREATE TRIGGER stack_layer_no_update BEFORE UPDATE ON stack_layer
BEGIN SELECT RAISE(ABORT, 'stack_layer is append-only'); END;
CREATE TRIGGER stack_layer_no_delete BEFORE DELETE ON stack_layer
BEGIN SELECT RAISE(ABORT, 'stack_layer is append-only'); END;

CREATE TRIGGER stack_assembly_no_delete BEFORE DELETE ON stack_assembly
BEGIN SELECT RAISE(ABORT, 'stack_assembly is append-only'); END;
CREATE TRIGGER stack_assembly_state_only BEFORE UPDATE ON stack_assembly
WHEN OLD.state <> 'pending'
  OR NEW.state = 'pending'
  OR NEW.stack_id IS NOT OLD.stack_id
  OR NEW.n IS NOT OLD.n
  OR NEW.trunk_sha IS NOT OLD.trunk_sha
  OR NEW.created_at IS NOT OLD.created_at
BEGIN SELECT RAISE(ABORT, 'stack_assembly only changes state, from pending, once'); END;

CREATE TRIGGER stack_push_no_delete BEFORE DELETE ON stack_push
BEGIN SELECT RAISE(ABORT, 'stack_push is append-only'); END;
CREATE TRIGGER stack_push_results_once BEFORE UPDATE ON stack_push
WHEN NEW.id IS NOT OLD.id
  OR NEW.stack_id IS NOT OLD.stack_id
  OR NEW.assembly IS NOT OLD.assembly
  OR NEW.plan_sha256 IS NOT OLD.plan_sha256
  OR NEW.approved_by IS NOT OLD.approved_by
  OR NEW.approved_at IS NOT OLD.approved_at
  OR (OLD.branches_pushed_at IS NOT NULL AND NEW.branches_pushed_at IS NOT OLD.branches_pushed_at)
  OR (OLD.pushed_shas IS NOT NULL AND NEW.pushed_shas IS NOT OLD.pushed_shas)
  OR (OLD.pr_numbers IS NOT NULL AND NEW.pr_numbers IS NOT OLD.pr_numbers)
  OR (OLD.gh_stack_number IS NOT NULL AND NEW.gh_stack_number IS NOT OLD.gh_stack_number)
BEGIN SELECT RAISE(ABORT, 'stack_push results are written once; the rest is fixed'); END;
