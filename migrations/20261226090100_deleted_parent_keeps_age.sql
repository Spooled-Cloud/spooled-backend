-- Deleting a job must not make its finished children young again.
--
-- The foreign key clears `parent_job_id` of the children of a deleted job, and
-- the trigger that stamps every UPDATE set their `updated_at`. For a failed or
-- dead-lettered job that is the time it failed: it counted as a failure of the
-- last day once more, escaped a purge with `older_than`, and its retention began
-- anew. A finished job keeps its stamp now when nothing but that link is cleared.
--
-- `update_updated_at` serves other tables too; only `jobs` has the column.

SET LOCAL lock_timeout = '5s';

CREATE OR REPLACE FUNCTION update_updated_at()
RETURNS TRIGGER AS $$
BEGIN
    IF TG_TABLE_NAME = 'jobs' THEN
        IF OLD.parent_job_id IS NOT NULL
           AND NEW.parent_job_id IS NULL
           AND NEW.status = OLD.status
           AND OLD.status IN ('completed', 'failed', 'deadletter', 'cancelled')
           AND NEW.updated_at = OLD.updated_at THEN
            RETURN NEW;
        END IF;
    END IF;
    NEW.updated_at = CURRENT_TIMESTAMP;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
