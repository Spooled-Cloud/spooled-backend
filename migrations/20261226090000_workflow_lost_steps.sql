-- A workflow remembers the steps that are deleted under it.
--
-- The outcome and the counters of a workflow came from the steps that are still
-- in `jobs`. POST /jobs/dlq/purge took a failed step away, and the workflow ended
-- 'completed'; so did one whose last steps had gone with their queue or had
-- expired before they ran. A workflow with no step left stayed open for ever and
-- kept its place under the plan's limit. Comparing with `total_jobs` is no way
-- out: retention removes completed steps too, on servers up to 0.1.133 also from
-- workflows that still run.
--
-- So a trigger for every deleted step (20261226090300) writes down what it counts
-- as, and everybody counts with `workflow_step_counts`. A table of its own,
-- because servers of the version before cannot live with a new column in
-- `workflows`. Without a foreign key: checking one locks the workflow before the
-- jobs that wait for the deleted one, the other way round than a step that
-- completes. Retention removes the rows of workflows that are gone.

SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS workflow_lost_steps (
    workflow_id TEXT NOT NULL,
    job_id TEXT NOT NULL,
    -- A key that may not use this queue does not see the workflow either.
    queue_name TEXT NOT NULL,
    -- 'cancelled' for a step that had not ended.
    outcome TEXT NOT NULL CHECK (outcome IN ('completed', 'failed', 'cancelled')),
    lost_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (workflow_id, job_id)
);

COMMENT ON TABLE workflow_lost_steps IS
    'Steps deleted from a workflow that can still change, and what they count as';

CREATE OR REPLACE FUNCTION workflow_step_counts(p_workflow_id TEXT)
RETURNS TABLE (steps BIGINT, active BIGINT, completed BIGINT, failed BIGINT, cancelled BIGINT)
LANGUAGE sql STABLE AS $$
    SELECT
        COUNT(*),
        COUNT(*) FILTER (WHERE status IN ('pending', 'scheduled', 'processing')),
        COUNT(*) FILTER (WHERE status = 'completed'),
        COUNT(*) FILTER (WHERE status IN ('failed', 'deadletter')),
        COUNT(*) FILTER (WHERE status = 'cancelled')
    FROM (
        SELECT status FROM jobs WHERE workflow_id = p_workflow_id
        UNION ALL
        SELECT outcome FROM workflow_lost_steps WHERE workflow_id = p_workflow_id
    ) step
$$;

COMMENT ON FUNCTION workflow_step_counts(TEXT) IS
    'The steps of a workflow by state, those that were deleted included';

-- As defined by 20261116120000_workflow_progress_row_lock, and now:
--  * with the deleted steps;
--  * a workflow runs from the claim of its first step on, not from the end of it.
--    SKIP LOCKED: whoever holds the row is claiming another step or ending one,
--    and one claim may hold steps of many workflows, so it must wait for none.
--    The scheduler catches up;
--  * a cancelled workflow stays cancelled and counts the steps that were running
--    then. Its counters stood still.
CREATE OR REPLACE FUNCTION update_workflow_progress()
RETURNS TRIGGER AS $$
DECLARE
    v_steps RECORD;
BEGIN
    IF NEW.workflow_id IS NULL THEN
        RETURN NEW;
    END IF;

    IF NEW.status = 'processing' THEN
        UPDATE workflows
        SET status = 'running', started_at = COALESCE(started_at, NOW())
        WHERE id = (
            SELECT id FROM workflows
            WHERE id = NEW.workflow_id AND status = 'pending'
            FOR NO KEY UPDATE SKIP LOCKED
        );
    ELSIF NEW.status IN ('completed', 'failed', 'deadletter', 'cancelled') THEN
        -- Serialize concurrent step transitions of one workflow before counting.
        PERFORM 1 FROM workflows WHERE id = NEW.workflow_id FOR UPDATE;
        SELECT * INTO v_steps FROM workflow_step_counts(NEW.workflow_id);

        UPDATE workflows
        SET
            completed_jobs = v_steps.completed,
            failed_jobs = v_steps.failed,
            status = CASE
                WHEN status = 'cancelled' THEN 'cancelled'
                WHEN v_steps.active > 0 THEN 'running'
                WHEN v_steps.failed > 0 THEN 'failed'
                WHEN v_steps.cancelled > 0 THEN 'cancelled'
                ELSE 'completed'
            END,
            completed_at = CASE
                WHEN status = 'cancelled' THEN completed_at
                WHEN v_steps.active = 0 THEN NOW()
                ELSE NULL
            END
        WHERE id = NEW.workflow_id
          AND (
              status IN ('pending', 'running')
              OR (
                  status = 'cancelled'
                  AND (completed_jobs, failed_jobs)
                      IS DISTINCT FROM (v_steps.completed::INT, v_steps.failed::INT)
              )
          );
    END IF;

    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

-- As defined by 20261116120100_deleted_dependency_closes_cancelled_dependents, and
-- now it writes the history of the jobs it cancels.
CREATE OR REPLACE FUNCTION cancel_blocked_dependents_of_deleted_job()
RETURNS TRIGGER AS $$
DECLARE
    v_reason TEXT := 'Dependency job ' || OLD.id || ' was deleted before it completed';
    v_sweep_reasons TEXT[] := ARRAY[
        'Dependency job failed or was deadlettered',
        'Parent job failed or was deadlettered'
    ];
BEGIN
    IF OLD.status IS DISTINCT FROM 'completed' THEN
        -- The dependents are found through the parent_job_id and
        -- job_dependencies indexes (a UNION, not an OR, which would scan the
        -- org's whole pending backlog for every deleted row). Rows are locked
        -- in id order within one call; NO KEY UPDATE does not block inserts
        -- that reference these rows by foreign key.
        PERFORM 1
        FROM jobs
        WHERE id IN (
                SELECT child.id FROM jobs child WHERE child.parent_job_id = OLD.id
                UNION
                SELECT jd.job_id FROM job_dependencies jd WHERE jd.depends_on_job_id = OLD.id
            )
          AND organization_id = OLD.organization_id
          AND (
              (status IN ('pending', 'scheduled') AND dependencies_met IS NOT TRUE)
              OR (status = 'cancelled' AND last_error = ANY(v_sweep_reasons))
          )
        ORDER BY id
        FOR NO KEY UPDATE;
        IF NOT FOUND THEN
            RETURN OLD;
        END IF;

        -- An any-join waits on while another of its dependencies can complete.
        WITH dependents AS (
            SELECT child.id FROM jobs child WHERE child.parent_job_id = OLD.id
            UNION
            SELECT jd.job_id FROM job_dependencies jd WHERE jd.depends_on_job_id = OLD.id
        ),
        cancelled AS (
            UPDATE jobs
            SET status = 'cancelled',
                last_error = v_reason,
                completed_at = NOW(),
                updated_at = NOW()
            WHERE id IN (SELECT id FROM dependents)
              AND organization_id = OLD.organization_id
              AND status IN ('pending', 'scheduled')
              AND dependencies_met IS NOT TRUE
              AND (
                  COALESCE(dependency_mode, 'all') <> 'any'
                  OR NOT EXISTS (
                      SELECT 1
                      FROM job_dependencies jd
                      JOIN jobs dep ON dep.id = jd.depends_on_job_id
                      WHERE jd.job_id = jobs.id
                        AND dep.id <> OLD.id
                        AND dep.organization_id = jobs.organization_id
                        AND dep.status NOT IN ('failed', 'deadletter', 'cancelled')
                  )
              )
            RETURNING id, organization_id
        )
        INSERT INTO job_history (id, job_id, event_type, details, created_at)
        SELECT gen_random_uuid()::TEXT, id, 'cancelled',
               jsonb_build_object('reason', 'A job it waits for was deleted',
                                  'organization_id', organization_id),
               NOW()
        FROM cancelled;

        -- Dependents the sweep already cancelled because this job failed: a
        -- retry would re-open them with the edge gone. Only the reason
        -- changes.
        UPDATE jobs
        SET last_error = v_reason
        WHERE id IN (
                SELECT child.id FROM jobs child WHERE child.parent_job_id = OLD.id
                UNION
                SELECT jd.job_id FROM job_dependencies jd WHERE jd.depends_on_job_id = OLD.id
            )
          AND organization_id = OLD.organization_id
          AND status = 'cancelled'
          AND last_error = ANY(v_sweep_reasons)
          AND (
              COALESCE(dependency_mode, 'all') <> 'any'
              OR NOT EXISTS (
                  SELECT 1
                  FROM job_dependencies jd
                  WHERE jd.job_id = jobs.id
                    AND jd.depends_on_job_id <> OLD.id
              )
          );
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;
