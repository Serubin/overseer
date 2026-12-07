-- Automatic build-output reclaim and per-task Rust target directories (D-23).

-- The target directory sr created for a task, with the device and inode it had then, so a
-- later deletion only touches that exact directory. NULL for tasks started before this.
ALTER TABLE task ADD COLUMN target_dir TEXT;
ALTER TABLE task ADD COLUMN target_root TEXT;
ALTER TABLE task ADD COLUMN target_dev INTEGER;
ALTER TABLE task ADD COLUMN target_ino INTEGER;

-- The parked state automatic reclaim last examined for a task, so it walks the worktree once
-- per state. The key is `<status>:<last attempt id>:<terminal event id or ->`.
CREATE TABLE reclaim_mark (
    task_id INTEGER PRIMARY KEY REFERENCES task(id),
    key     TEXT NOT NULL,
    at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
