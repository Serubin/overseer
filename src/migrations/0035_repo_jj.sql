-- Optional jj mode, per repo and off by default: `checkout` watches for jj rewriting a task's
-- branch; `workers` is reserved for jj workspaces and refused until they are built.
ALTER TABLE repo ADD COLUMN jj TEXT NOT NULL DEFAULT 'off'
    CHECK (jj IN ('off', 'checkout', 'workers'));
