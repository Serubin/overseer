-- A prompt test keeps the projects the user approved (D-68): no row joins after approval.
DROP TRIGGER prompt_test_project_before_start;
CREATE TRIGGER prompt_test_project_before_approval BEFORE INSERT ON prompt_test_project
WHEN EXISTS (SELECT 1 FROM prompt_test
             WHERE id = NEW.test_id AND (approved_at IS NOT NULL OR started_at IS NOT NULL))
BEGIN SELECT RAISE(ABORT, 'an approved prompt test keeps its projects'); END;
