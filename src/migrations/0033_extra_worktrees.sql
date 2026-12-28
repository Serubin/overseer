-- Git worktrees a task's worker made besides the one sr made (D-61). Each row is one git
-- registration, identified by its admin directory name and the creation entry of its reflog.
CREATE TABLE task_extra_worktree (
    id             INTEGER PRIMARY KEY,
    task_id        INTEGER NOT NULL REFERENCES task(id),
    attempt_id     INTEGER REFERENCES attempt(id),
    repo_id        INTEGER NOT NULL REFERENCES repo(id),
    -- Raw text from the worker's command, as git listed it; always escape before printing.
    path           TEXT NOT NULL,
    admin_id       TEXT NOT NULL CHECK (length(admin_id) > 0),
    stamp          TEXT NOT NULL CHECK (length(stamp) > 0),
    -- The full ref the worktree had checked out when recorded; NULL when detached.
    branch         TEXT,
    -- Whether that branch did not exist before the worker's command.
    branch_created INTEGER NOT NULL DEFAULT 0 CHECK (branch_created IN (0, 1)),
    head           TEXT,
    recorded_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    state          TEXT NOT NULL DEFAULT 'recorded'
                   CHECK (state IN ('recorded', 'removed', 'kept', 'gone')),
    reason         TEXT,
    branch_state   TEXT NOT NULL DEFAULT 'none'
                   CHECK (branch_state IN ('none', 'pending', 'deleted', 'kept')),
    settled_at     TEXT,
    UNIQUE (repo_id, admin_id, stamp)
);
CREATE INDEX task_extra_worktree_task ON task_extra_worktree(task_id);

-- The worktrees a Bash call that runs `git worktree add` started with, until its result event.
CREATE TABLE worktree_probe (
    attempt_id  INTEGER NOT NULL REFERENCES attempt(id),
    tool_use_id TEXT NOT NULL,
    taken_at    INTEGER NOT NULL,
    snapshot    TEXT NOT NULL,
    PRIMARY KEY (attempt_id, tool_use_id)
);
