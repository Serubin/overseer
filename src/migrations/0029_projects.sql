-- Projects group repos under one Director (D-46): a member workspace shares the Director's Orca
-- run, so every reader of `workspace.orca_run_id` keeps working. Roles are claimed by a chat
-- (`sr role claim`); the Chief of Staff has no workspace, only a stored run.
CREATE TABLE project (
    id                    INTEGER PRIMARY KEY,
    name                  TEXT NOT NULL UNIQUE COLLATE NOCASE CHECK (length(name) BETWEEN 1 AND 40),
    director_workspace_id INTEGER NOT NULL REFERENCES workspace(id),
    created_at            TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

ALTER TABLE workspace ADD COLUMN project_id INTEGER REFERENCES project(id);
CREATE INDEX workspace_project ON workspace(project_id);

CREATE TABLE chief_of_staff (
    id          INTEGER PRIMARY KEY CHECK (id = 1),
    orca_run_id TEXT NOT NULL
);

-- One row per successful claim of a role: which run it ended on, and the run it replaced.
CREATE TABLE role_claim (
    id           INTEGER PRIMARY KEY,
    role         TEXT NOT NULL CHECK (role IN ('director', 'chief-of-staff')),
    project_id   INTEGER REFERENCES project(id),
    workspace_id INTEGER REFERENCES workspace(id),
    run          TEXT NOT NULL,
    previous_run TEXT,
    how          TEXT NOT NULL
                 CHECK (how IN ('held', 'adopted', 'took-over', 'replaced-forgotten', 'created')),
    at           TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX role_claim_role ON role_claim(role, workspace_id, id);
