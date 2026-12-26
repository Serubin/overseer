-- Whether failed plan reviews may continue past the cap of 4 while their failing count falls
-- (D-56). Fixed at creation; the tasks that exist today keep the cap, so the column defaults to 0.
ALTER TABLE task ADD COLUMN plan_converging INTEGER NOT NULL DEFAULT 0
    CHECK (plan_converging IN (0, 1));

CREATE TRIGGER task_plan_converging_fixed BEFORE UPDATE ON task
WHEN NEW.plan_converging IS NOT OLD.plan_converging
BEGIN SELECT RAISE(ABORT, 'task.plan_converging is fixed at creation'); END;
CREATE TRIGGER task_plan_converging_insert_ok BEFORE INSERT ON task
BEGIN
    SELECT RAISE(ABORT, 'only a build or debug task under the round decider can converge')
    WHERE NEW.plan_converging = 1
      AND (NEW.kind NOT IN ('build', 'debug') OR NEW.round_rules != 'agent');
END;
