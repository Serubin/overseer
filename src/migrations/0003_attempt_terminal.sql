-- The worker's Orca terminal handle, from worker-list; lets cleanup prove a forgotten worker gone.
ALTER TABLE attempt ADD COLUMN terminal TEXT;
