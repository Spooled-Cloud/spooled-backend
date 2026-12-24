-- Write down every step that is deleted from a workflow (20261226090000).
--
-- BEFORE each row: one statement may delete many steps of a workflow, and the
-- triggers that run after it cancel the jobs that waited for them and count what
-- is left. By then all of its deleted steps must be noted. Noted one after the
-- other in those triggers, the first count missed the rest, and a workflow with a
-- failed step could end 'cancelled'.
--
-- A failed workflow can be retried, so its steps are noted too. A completed or
-- cancelled one does not change any more.
--
-- Creating a trigger waits for the transactions that write to `jobs`, and
-- later writers wait behind it, so it is asked for in short tries.

SET LOCAL lock_timeout = '500ms';

CREATE OR REPLACE FUNCTION note_lost_workflow_step()
RETURNS TRIGGER AS $$
BEGIN
    INSERT INTO workflow_lost_steps (workflow_id, job_id, queue_name, outcome)
    SELECT id, OLD.id, OLD.queue_name, CASE
            WHEN OLD.status = 'completed' THEN 'completed'
            WHEN OLD.status IN ('failed', 'deadletter') THEN 'failed'
            ELSE 'cancelled'
        END
    FROM workflows
    WHERE id = OLD.workflow_id AND status IN ('pending', 'running', 'failed')
    ON CONFLICT DO NOTHING;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_trigger
        WHERE tgname = 'trigger_note_lost_workflow_step' AND tgrelid = 'jobs'::regclass
    ) THEN
        RETURN;
    END IF;
    FOR v_try IN 1..20 LOOP
        BEGIN
            CREATE TRIGGER trigger_note_lost_workflow_step
                BEFORE DELETE ON jobs
                FOR EACH ROW
                WHEN (OLD.workflow_id IS NOT NULL)
                EXECUTE FUNCTION note_lost_workflow_step();
            EXIT;
        EXCEPTION WHEN lock_not_available THEN
            IF v_try = 20 THEN
                RAISE;
            END IF;
            PERFORM pg_sleep(1);
        END;
    END LOOP;
END $$;
