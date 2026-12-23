-- Handoffs and needs-you items (D-47). A handoff carries the user's words from the Chief of
-- Staff to a Director; a needs-you item is one stop that waits for the user, with one asker.
-- Wakes are recorded in an append-only table, so a wake is never sent twice.
CREATE TABLE handoff (
    id                INTEGER PRIMARY KEY,
    workspace_id      INTEGER NOT NULL REFERENCES workspace(id),
    project_id        INTEGER REFERENCES project(id),
    words             TEXT NOT NULL
                      CHECK (length(CAST(words AS BLOB)) BETWEEN 1 AND 65536
                             AND instr(words, char(0)) = 0),
    notes             TEXT CHECK (notes IS NULL OR (length(CAST(notes AS BLOB)) <= 16384
                                                    AND instr(notes, char(0)) = 0)),
    created_session   TEXT,
    created_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    returned_reason   TEXT,
    returned_at       TEXT,
    chief_seen_at     TEXT
);
CREATE TRIGGER handoff_words_fixed BEFORE UPDATE OF words, notes, workspace_id, project_id
ON handoff BEGIN SELECT RAISE(ABORT, 'a handoff keeps the user''s words'); END;
CREATE TRIGGER handoff_no_delete BEFORE DELETE ON handoff
BEGIN SELECT RAISE(ABORT, 'handoffs are never deleted'); END;

CREATE TABLE handoff_task (
    handoff_id INTEGER NOT NULL REFERENCES handoff(id),
    task_id    INTEGER NOT NULL REFERENCES task(id),
    PRIMARY KEY (handoff_id, task_id)
);
CREATE INDEX handoff_task_task ON handoff_task(task_id);

CREATE TABLE needs_you (
    id            INTEGER PRIMARY KEY,
    task_id       INTEGER NOT NULL REFERENCES task(id),
    kind          TEXT NOT NULL
                  CHECK (kind IN ('plan', 'doc', 'gate', 'interrupt', 'question',
                                  'stack_ready', 'other')),
    -- The interrupt or question number; 0 for the other kinds.
    ref_id        INTEGER NOT NULL DEFAULT 0,
    -- What is being decided: `r3 1a2b3c4d5e6f`, `I-4`, `Q-2`, `<stack> <sha12>`, `<stage> <sha12>`.
    pin           TEXT NOT NULL,
    asker         TEXT NOT NULL CHECK (asker IN ('owner', 'chief')),
    user_here     INTEGER NOT NULL CHECK (user_here IN (0, 1)),
    question      TEXT NOT NULL,
    choices       TEXT NOT NULL,
    filed_session TEXT,
    filed_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    voided_by     INTEGER REFERENCES needs_you(id),
    voided_at     TEXT,
    void_reason   TEXT,
    decision      TEXT CHECK (decision IN ('approve', 'changes', 'not_yet', 'answer', 'closed')),
    decision_text TEXT,
    decision_via  TEXT CHECK (decision_via IN ('chief', 'owner')),
    decided_at    TEXT,
    -- How many decisions the item has had; a held item can be decided again.
    decision_seq  INTEGER NOT NULL DEFAULT 0,
    acted_at      TEXT
);
-- One open item per stop; a held item (`not_yet`) is still open.
CREATE UNIQUE INDEX needs_you_open ON needs_you(task_id, kind, ref_id)
WHERE voided_at IS NULL AND (decision IS NULL OR decision = 'not_yet');
CREATE INDEX needs_you_task ON needs_you(task_id, kind, ref_id, id);
CREATE TRIGGER needs_you_no_delete BEFORE DELETE ON needs_you
BEGIN SELECT RAISE(ABORT, 'needs-you items are never deleted'); END;

CREATE TABLE needs_you_show (
    id             INTEGER PRIMARY KEY,
    item_id        INTEGER NOT NULL REFERENCES needs_you(id),
    session        TEXT NOT NULL,
    first_shown_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (item_id, session)
);
CREATE TRIGGER needs_you_show_no_update BEFORE UPDATE ON needs_you_show
BEGIN SELECT RAISE(ABORT, 'needs_you_show is append-only'); END;
CREATE TRIGGER needs_you_show_no_delete BEFORE DELETE ON needs_you_show
BEGIN SELECT RAISE(ABORT, 'needs_you_show is append-only'); END;

CREATE TABLE needs_you_answer (
    id         INTEGER PRIMARY KEY,
    session    TEXT NOT NULL,
    entry_uuid TEXT NOT NULL,
    item_id    INTEGER NOT NULL REFERENCES needs_you(id),
    used_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (session, entry_uuid)
);
CREATE TRIGGER needs_you_answer_no_update BEFORE UPDATE ON needs_you_answer
BEGIN SELECT RAISE(ABORT, 'needs_you_answer is append-only'); END;
CREATE TRIGGER needs_you_answer_no_delete BEFORE DELETE ON needs_you_answer
BEGIN SELECT RAISE(ABORT, 'needs_you_answer is append-only'); END;

-- One row per attempt or change of a wake; its state is its latest row.
CREATE TABLE wake_attempt (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL,
    ref         TEXT NOT NULL,
    run         TEXT,
    at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    deadline_at TEXT,
    result      TEXT NOT NULL
);
CREATE INDEX wake_attempt_ref ON wake_attempt(kind, ref, id);
CREATE TRIGGER wake_attempt_no_update BEFORE UPDATE ON wake_attempt
BEGIN SELECT RAISE(ABORT, 'wake_attempt is append-only'); END;
CREATE TRIGGER wake_attempt_no_delete BEFORE DELETE ON wake_attempt
BEGIN SELECT RAISE(ABORT, 'wake_attempt is append-only'); END;
