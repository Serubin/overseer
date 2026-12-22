-- A design stack's PRs open as drafts and are marked ready by `sr stack ready` (D-44). A push is
-- complete once `completed_at` is set: a stack of one PR, or a repo that refuses drafts, has no
-- GitHub stack number to tell by. `pr_mode` says what the push did with PRs.
ALTER TABLE stack_push ADD COLUMN completed_at TEXT;
ALTER TABLE stack_push ADD COLUMN pr_mode TEXT
    CHECK (pr_mode IS NULL OR pr_mode IN ('ready', 'draft', 'none'));

UPDATE stack_push
   SET completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), pr_mode = 'ready'
 WHERE branches_pushed_at IS NOT NULL AND pr_numbers IS NOT NULL AND gh_stack_number IS NOT NULL;

DROP TRIGGER stack_push_results_once;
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
  OR (OLD.completed_at IS NOT NULL AND NEW.completed_at IS NOT OLD.completed_at)
  OR (OLD.pr_mode IS NOT NULL AND NEW.pr_mode IS NOT OLD.pr_mode)
BEGIN SELECT RAISE(ABORT, 'stack_push results are written once; the rest is fixed'); END;

-- One run of `sr stack ready` (kind `ready`, with the sha of the plan the user saw) or one
-- turning of PRs back to draft (kind `undo`, by the command or by a push). Written before any
-- GitHub write; `done_at` and `gh_stack_number` are filled once, and nothing else changes.
CREATE TABLE stack_ready (
    id              INTEGER PRIMARY KEY,
    stack_id        INTEGER NOT NULL REFERENCES stack(id),
    assembly        INTEGER NOT NULL,
    kind            TEXT NOT NULL CHECK (kind IN ('ready', 'undo')),
    plan_sha256     TEXT,
    by              TEXT NOT NULL CHECK (by IN ('coordinator', 'push')),
    design_id       INTEGER,
    tasks           TEXT NOT NULL CHECK (json_valid(tasks)),
    words           TEXT CHECK (words IS NULL OR length(words) BETWEEN 1 AND 2000),
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    done_at         TEXT,
    gh_stack_number INTEGER,
    FOREIGN KEY (stack_id, assembly) REFERENCES stack_assembly(stack_id, n)
);
CREATE INDEX stack_ready_stack ON stack_ready(stack_id, id);

CREATE TRIGGER stack_ready_insert_ok BEFORE INSERT ON stack_ready
BEGIN
    SELECT RAISE(ABORT, 'a ready row belongs to a design stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack WHERE id = NEW.stack_id AND kind = 'design');
    SELECT RAISE(ABORT, 'a ready row names the plan sha256 and the coordinator')
    WHERE NEW.kind = 'ready' AND (NEW.plan_sha256 IS NULL OR NEW.by <> 'coordinator');
    SELECT RAISE(ABORT, 'an undo row names no plan')
    WHERE NEW.kind = 'undo' AND (NEW.plan_sha256 IS NOT NULL OR NEW.words IS NOT NULL);
    SELECT RAISE(ABORT, 'a new ready row starts unfinished')
    WHERE NEW.done_at IS NOT NULL OR NEW.gh_stack_number IS NOT NULL;
END;
CREATE TRIGGER stack_ready_results_once BEFORE UPDATE ON stack_ready
WHEN NEW.id IS NOT OLD.id
  OR NEW.stack_id IS NOT OLD.stack_id
  OR NEW.assembly IS NOT OLD.assembly
  OR NEW.kind IS NOT OLD.kind
  OR NEW.plan_sha256 IS NOT OLD.plan_sha256
  OR NEW.by IS NOT OLD.by
  OR NEW.design_id IS NOT OLD.design_id
  OR NEW.tasks IS NOT OLD.tasks
  OR NEW.words IS NOT OLD.words
  OR NEW.created_at IS NOT OLD.created_at
  OR (OLD.done_at IS NOT NULL AND NEW.done_at IS NOT OLD.done_at)
  OR (OLD.gh_stack_number IS NOT NULL AND NEW.gh_stack_number IS NOT OLD.gh_stack_number)
  OR (OLD.done_at IS NOT NULL AND NEW.gh_stack_number IS NOT OLD.gh_stack_number)
BEGIN SELECT RAISE(ABORT, 'stack_ready results are written once; the rest is fixed'); END;
CREATE TRIGGER stack_ready_no_delete BEFORE DELETE ON stack_ready
BEGIN SELECT RAISE(ABORT, 'stack_ready is append-only'); END;

-- A PR that `sr stack ready` opened in a repo that refuses drafts. A push row is never rewritten,
-- so the PR is recorded here.
CREATE TABLE stack_ready_pr (
    id         INTEGER PRIMARY KEY,
    ready_id   INTEGER NOT NULL REFERENCES stack_ready(id),
    stack_id   INTEGER NOT NULL REFERENCES stack(id),
    task_id    INTEGER NOT NULL REFERENCES task(id),
    branch     TEXT NOT NULL,
    pr_number  INTEGER NOT NULL CHECK (pr_number > 0),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (stack_id, pr_number)
);

CREATE TRIGGER stack_ready_pr_insert_ok BEFORE INSERT ON stack_ready_pr
BEGIN
    SELECT RAISE(ABORT, 'a PR belongs to a ready row of its own stack')
    WHERE NOT EXISTS (SELECT 1 FROM stack_ready
                      WHERE id = NEW.ready_id AND stack_id = NEW.stack_id AND kind = 'ready');
END;
CREATE TRIGGER stack_ready_pr_no_update BEFORE UPDATE ON stack_ready_pr
BEGIN SELECT RAISE(ABORT, 'stack_ready_pr is append-only'); END;
CREATE TRIGGER stack_ready_pr_no_delete BEFORE DELETE ON stack_ready_pr
BEGIN SELECT RAISE(ABORT, 'stack_ready_pr is append-only'); END;
