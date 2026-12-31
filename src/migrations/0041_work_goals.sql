-- Goals, short names and links between tasks. They are display data: nothing derives a stage,
-- an approval, a check, a stack order or a cleanup from them.
CREATE TABLE work_goal (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 60),
    summary    TEXT NOT NULL CHECK (length(summary) BETWEEN 1 AND 160),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    -- A goal belongs to a project, or to a repo that is in none.
    project_id INTEGER REFERENCES project(id),
    repo_id    INTEGER REFERENCES repo(id),
    CHECK ((project_id IS NULL) <> (repo_id IS NULL))
);

-- No row means no goal and no short name.
CREATE TABLE task_label (
    task_id    INTEGER PRIMARY KEY REFERENCES task(id),
    goal_id    INTEGER REFERENCES work_goal(id),
    short_name TEXT CHECK (length(short_name) BETWEEN 1 AND 48),
    about      TEXT CHECK (length(about) BETWEEN 1 AND 160)
);
CREATE INDEX task_label_goal ON task_label(goal_id);

-- `after`: from starts after to. `replaces`: from replaces the canceled task to.
CREATE TABLE task_link (
    kind         TEXT NOT NULL CHECK (kind IN ('after', 'replaces')),
    from_task_id INTEGER NOT NULL REFERENCES task(id),
    to_task_id   INTEGER NOT NULL REFERENCES task(id),
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (kind, from_task_id, to_task_id),
    CHECK (from_task_id <> to_task_id)
);
CREATE UNIQUE INDEX task_link_one_replacement ON task_link(to_task_id) WHERE kind = 'replaces';

CREATE TABLE work_map_log (
    id      INTEGER PRIMARY KEY,
    at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    actor   TEXT NOT NULL CHECK (actor IN ('director', 'feature', 'sr')),
    action  TEXT NOT NULL,
    goal_id INTEGER REFERENCES work_goal(id),
    task_id INTEGER REFERENCES task(id),
    old     TEXT,
    new     TEXT
);
CREATE TRIGGER work_map_log_no_update BEFORE UPDATE ON work_map_log
BEGIN SELECT RAISE(ABORT, 'work_map_log is append-only'); END;
CREATE TRIGGER work_map_log_no_delete BEFORE DELETE ON work_map_log
BEGIN SELECT RAISE(ABORT, 'work_map_log is append-only'); END;

CREATE TRIGGER work_goal_no_delete BEFORE DELETE ON work_goal
BEGIN SELECT RAISE(ABORT, 'goals are never deleted'); END;
CREATE TRIGGER work_goal_moves_only_to_its_project BEFORE UPDATE OF project_id, repo_id ON work_goal
WHEN NOT (NEW.project_id IS OLD.project_id AND NEW.repo_id IS OLD.repo_id)
 AND NOT (OLD.repo_id IS NOT NULL AND NEW.repo_id IS NULL
          AND EXISTS (SELECT 1 FROM workspace
                      WHERE repo_id = OLD.repo_id AND project_id = NEW.project_id))
BEGIN SELECT RAISE(ABORT, 'a goal moves only from a repo to the project that repo is in'); END;

-- A goal covers a repo when it is the repo's own, or its project has a workspace of the repo.
CREATE TRIGGER task_label_insert_covered BEFORE INSERT ON task_label
WHEN NEW.goal_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM task t
    JOIN workspace tw ON tw.id = t.workspace_id
    JOIN work_goal g ON g.id = NEW.goal_id
    WHERE t.id = NEW.task_id
      AND (g.repo_id = tw.repo_id
           OR g.project_id IN (SELECT project_id FROM workspace WHERE repo_id = tw.repo_id)))
BEGIN SELECT RAISE(ABORT, 'the goal does not cover the task''s repo'); END;
CREATE TRIGGER task_label_update_covered BEFORE UPDATE OF task_id, goal_id ON task_label
WHEN NEW.goal_id IS NOT NULL AND NOT EXISTS (
    SELECT 1 FROM task t
    JOIN workspace tw ON tw.id = t.workspace_id
    JOIN work_goal g ON g.id = NEW.goal_id
    WHERE t.id = NEW.task_id
      AND (g.repo_id = tw.repo_id
           OR g.project_id IN (SELECT project_id FROM workspace WHERE repo_id = tw.repo_id)))
BEGIN SELECT RAISE(ABORT, 'the goal does not cover the task''s repo'); END;
