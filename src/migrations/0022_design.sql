-- Designs: every new build and debug task links to an approved design doc or to the user's
-- request (D-34). Additive: no table is rebuilt.

-- The flow a task runs under. Every task that exists now keeps `user`; `task add` copies the
-- repo's setting onto build and debug tasks only, and the trigger below fixes it after that.
ALTER TABLE repo ADD COLUMN plan_approval TEXT NOT NULL DEFAULT 'auto'
    CHECK (plan_approval IN ('auto', 'user'));
ALTER TABLE task ADD COLUMN plan_approval TEXT NOT NULL DEFAULT 'user'
    CHECK (plan_approval IN ('auto', 'user'));
-- A doc task whose revisions must parse as a design; `revises_task_id` names the design it
-- replaces. Both are fixed at creation.
ALTER TABLE task ADD COLUMN design_doc INTEGER NOT NULL DEFAULT 0
    CHECK (design_doc IN (0, 1));
ALTER TABLE task ADD COLUMN revises_task_id INTEGER REFERENCES task(id);

CREATE TRIGGER task_plan_approval_fixed BEFORE UPDATE ON task
WHEN NEW.plan_approval IS NOT OLD.plan_approval
BEGIN SELECT RAISE(ABORT, 'task.plan_approval is fixed at creation'); END;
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

-- One row per submitted design-doc revision, or per user request. A request holds the user's own
-- words in `source` and has no approval: it is not the user's approved design.
CREATE TABLE design (
    id         INTEGER PRIMARY KEY,
    origin     TEXT NOT NULL CHECK (origin IN ('doc', 'request')),
    -- The design doc task, or the build or debug task the request came with.
    task_id    INTEGER NOT NULL REFERENCES task(id),
    doc_id     INTEGER UNIQUE REFERENCES doc(id),
    source     TEXT,
    goal       TEXT NOT NULL CHECK (length(goal) > 0),
    sections   TEXT NOT NULL CHECK (json_valid(sections)),
    sha256     TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK ((origin = 'doc' AND doc_id IS NOT NULL AND source IS NULL)
        OR (origin = 'request' AND doc_id IS NULL AND source IS NOT NULL))
);
CREATE UNIQUE INDEX design_one_request_per_task ON design(task_id) WHERE origin = 'request';
CREATE INDEX design_task ON design(task_id);

-- The numbered "done" items, 1 to n.
CREATE TABLE design_item (
    design_id INTEGER NOT NULL REFERENCES design(id),
    n         INTEGER NOT NULL CHECK (n >= 1),
    text      TEXT NOT NULL CHECK (length(text) > 0),
    PRIMARY KEY (design_id, n)
);

-- A task pinned to one design row, and the items it covers.
CREATE TABLE design_link (
    id        INTEGER PRIMARY KEY,
    task_id   INTEGER NOT NULL REFERENCES task(id),
    design_id INTEGER NOT NULL REFERENCES design(id),
    event_id  INTEGER NOT NULL REFERENCES task_event(id),
    linked_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (task_id, design_id),
    UNIQUE (id, design_id)
);
CREATE INDEX design_link_design ON design_link(design_id);

CREATE TABLE design_link_item (
    link_id   INTEGER NOT NULL,
    design_id INTEGER NOT NULL,
    n         INTEGER NOT NULL,
    PRIMARY KEY (link_id, n),
    FOREIGN KEY (link_id, design_id) REFERENCES design_link(id, design_id),
    FOREIGN KEY (design_id, n) REFERENCES design_item(design_id, n)
);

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

CREATE TRIGGER design_no_update BEFORE UPDATE ON design
BEGIN SELECT RAISE(ABORT, 'design is append-only'); END;
CREATE TRIGGER design_no_delete BEFORE DELETE ON design
BEGIN SELECT RAISE(ABORT, 'design is append-only'); END;
CREATE TRIGGER design_item_no_update BEFORE UPDATE ON design_item
BEGIN SELECT RAISE(ABORT, 'design_item is append-only'); END;
CREATE TRIGGER design_item_no_delete BEFORE DELETE ON design_item
BEGIN SELECT RAISE(ABORT, 'design_item is append-only'); END;
CREATE TRIGGER design_link_no_update BEFORE UPDATE ON design_link
BEGIN SELECT RAISE(ABORT, 'design_link is append-only'); END;
CREATE TRIGGER design_link_no_delete BEFORE DELETE ON design_link
BEGIN SELECT RAISE(ABORT, 'design_link is append-only'); END;
CREATE TRIGGER design_link_item_no_update BEFORE UPDATE ON design_link_item
BEGIN SELECT RAISE(ABORT, 'design_link_item is append-only'); END;
CREATE TRIGGER design_link_item_no_delete BEFORE DELETE ON design_link_item
BEGIN SELECT RAISE(ABORT, 'design_link_item is append-only'); END;
