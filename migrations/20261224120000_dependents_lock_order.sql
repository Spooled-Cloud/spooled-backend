-- Completions that share dependents lock them in one order.
--
-- update_dependent_jobs updated the waiting dependents of a completed job in
-- whatever order the plan returned them. Two steps of a workflow that shared
-- several dependents and finished together locked them in different orders and
-- deadlocked. Postgres rolled one completion back: its worker got a 500 for
-- work that was done, and the step ran again after its lease.
--
-- The trigger now locks the dependents in id order before it updates them. It
-- reads their ids first: a job without dependents costs that one lookup, and
-- the rows are found by id whatever the planner thinks of the join.
--
-- Everything else is as defined by 20261116120400_dependent_jobs_trigger_scope.

SET LOCAL lock_timeout = '5s';

CREATE OR REPLACE FUNCTION update_dependent_jobs()
RETURNS TRIGGER AS $$
DECLARE
    v_dependents TEXT[];
BEGIN
    IF NEW.status = 'completed' AND (OLD.status IS NULL OR OLD.status != 'completed') THEN
        SELECT array_agg(job_id) INTO v_dependents
        FROM job_dependencies
        WHERE depends_on_job_id = NEW.id;

        IF v_dependents IS NOT NULL THEN
            PERFORM 1
            FROM jobs
            WHERE id = ANY(v_dependents)
              AND status IN ('pending', 'scheduled')
            ORDER BY id
            FOR NO KEY UPDATE;

            UPDATE jobs
            SET
                dependencies_met = check_job_dependencies_met(id),
                updated_at = NOW()
            WHERE id = ANY(v_dependents)
              AND status IN ('pending', 'scheduled');
        END IF;
    END IF;

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
