-- 1 when the reviewer marked each finding for the two plan-review labels (D-67). Rows from before
-- read 0; the first marked verdict is the lowest id with marked = 1.
ALTER TABLE plan_verdict ADD COLUMN marked INTEGER NOT NULL DEFAULT 0
  CHECK (marked IN (0, 1));
