-- Reading a task's workers, and a worker's events, without scanning either table.
CREATE INDEX attempt_task ON attempt(task_id);
CREATE INDEX task_event_attempt ON task_event(attempt_id, kind);
