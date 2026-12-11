-- Watches (D-29): a condition on a task and one fixed action, checked by `sr watch --once` and
-- by the commands that record a task done. Base sync is an opt-in repo setting.

ALTER TABLE repo ADD COLUMN sync_base INTEGER NOT NULL DEFAULT 0 CHECK (sync_base IN (0, 1));

CREATE TABLE watch (
    id             INTEGER PRIMARY KEY,
    workspace_id   INTEGER NOT NULL REFERENCES workspace(id),
    condition      TEXT NOT NULL CHECK (condition IN ('pr_ready', 'done', 'merged')),
    source_task_id INTEGER NOT NULL REFERENCES task(id),
    action         TEXT NOT NULL CHECK (action IN ('merge', 'start', 'rebase', 'notify')),
    target_task_id INTEGER REFERENCES task(id),
    state          TEXT NOT NULL DEFAULT 'pending'
                   CHECK (state IN ('pending', 'firing', 'fired', 'needs_attention', 'canceled')),
    reason         TEXT,
    approval_n     INTEGER NOT NULL DEFAULT 0,
    claimed_pid    INTEGER,
    claimed_at     TEXT,
    checked_at     TEXT,
    last_outcome   TEXT,
    last_detail    TEXT,
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK ((condition = 'pr_ready' AND action IN ('merge', 'notify'))
        OR (condition = 'done' AND action IN ('start', 'notify'))
        OR (condition = 'merged' AND action IN ('rebase', 'notify'))),
    CHECK ((action IN ('start', 'rebase')) = (target_task_id IS NOT NULL))
);
CREATE INDEX watch_source ON watch(source_task_id);
CREATE INDEX watch_state ON watch(state);

CREATE TRIGGER watch_no_delete BEFORE DELETE ON watch
BEGIN SELECT RAISE(ABORT, 'watches are never deleted; cancel one'); END;
CREATE TRIGGER watch_identity_fixed BEFORE UPDATE ON watch
WHEN NEW.id != OLD.id OR NEW.workspace_id != OLD.workspace_id OR NEW.condition != OLD.condition
  OR NEW.source_task_id != OLD.source_task_id OR NEW.action != OLD.action
  OR NEW.target_task_id IS NOT OLD.target_task_id
BEGIN SELECT RAISE(ABORT, 'a watch''s condition, task and action are fixed'); END;
CREATE TRIGGER watch_closed_stays BEFORE UPDATE OF state ON watch
WHEN OLD.state IN ('fired', 'canceled') AND NEW.state != OLD.state
BEGIN SELECT RAISE(ABORT, 'a fired or canceled watch never changes state'); END;
CREATE TRIGGER watch_firing_never_pending BEFORE UPDATE OF state ON watch
WHEN OLD.state = 'firing' AND NEW.state = 'pending'
BEGIN SELECT RAISE(ABORT, 'a claimed watch never returns to pending'); END;
CREATE TRIGGER watch_rearm_needs_approval BEFORE UPDATE OF state ON watch
WHEN OLD.state = 'needs_attention' AND NEW.state = 'pending'
 AND (NEW.approval_n = OLD.approval_n
      OR NOT EXISTS (SELECT 1 FROM watch_approval a WHERE a.watch_id = NEW.id AND a.n = NEW.approval_n))
BEGIN SELECT RAISE(ABORT, 'a watch needing attention is re-armed with a new approval'); END;

-- What the user approved: the pin JSON and its digest, one row per approval.
CREATE TABLE watch_approval (
    watch_id    INTEGER NOT NULL REFERENCES watch(id),
    n           INTEGER NOT NULL,
    pin         TEXT NOT NULL CHECK (json_valid(pin)),
    digest      TEXT NOT NULL,
    approved_by TEXT NOT NULL,
    session_id  TEXT,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (watch_id, n)
);
CREATE TRIGGER watch_approval_no_update BEFORE UPDATE ON watch_approval
BEGIN SELECT RAISE(ABORT, 'watch_approval is append-only'); END;
CREATE TRIGGER watch_approval_no_delete BEFORE DELETE ON watch_approval
BEGIN SELECT RAISE(ABORT, 'watch_approval is append-only'); END;

-- Every evaluation outcome, transition and action of a watch, or of a repo's base sync.
CREATE TABLE watch_event (
    id         INTEGER PRIMARY KEY,
    watch_id   INTEGER REFERENCES watch(id),
    repo_id    INTEGER REFERENCES repo(id),
    kind       TEXT NOT NULL,
    actor      TEXT NOT NULL,
    body       TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK ((watch_id IS NULL) != (repo_id IS NULL))
);
CREATE INDEX watch_event_watch ON watch_event(watch_id, id);
CREATE INDEX watch_event_repo ON watch_event(repo_id, id);
CREATE TRIGGER watch_event_no_update BEFORE UPDATE ON watch_event
BEGIN SELECT RAISE(ABORT, 'watch_event is append-only'); END;
CREATE TRIGGER watch_event_no_delete BEFORE DELETE ON watch_event
BEGIN SELECT RAISE(ABORT, 'watch_event is append-only'); END;

-- The last base-sync outcome of each repo.
CREATE TABLE repo_sync (
    repo_id    INTEGER PRIMARY KEY REFERENCES repo(id),
    checked_at TEXT NOT NULL,
    outcome    TEXT NOT NULL,
    detail     TEXT NOT NULL
);

-- When `sr watch --once` last ran and how it ended.
CREATE TABLE watch_heartbeat (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    at      TEXT NOT NULL,
    outcome TEXT NOT NULL,
    detail  TEXT
);
