-- Remove what no version of the server, its scripts or its guides ever used.
--
-- process_due_schedules() would enqueue the jobs of due schedules past every
-- limit of a plan, maintain_job_partitions() fails on its first call (it calls a
-- function that does not exist; the maintenance script uses
-- maintain_jobs_partitions()), jobs_view blocks a change of the columns it
-- repeats, archive_completed_jobs() moves jobs into a table nothing reads, and
-- the increment_job_* functions count what nothing shows.
--
-- jobs_archive goes only when it is empty: somebody who called the function by
-- hand has jobs in it. An object that something else in the database depends on
-- stays as well.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    v_drop TEXT;
    v_archived BOOLEAN := FALSE;
BEGIN
    IF to_regclass('jobs_archive') IS NOT NULL THEN
        SELECT EXISTS (SELECT 1 FROM jobs_archive) INTO v_archived;
    END IF;
    IF v_archived THEN
        RAISE NOTICE 'jobs_archive holds jobs and stays';
    END IF;

    FOREACH v_drop IN ARRAY ARRAY[
        'FUNCTION IF EXISTS process_due_schedules()',
        'PROCEDURE IF EXISTS maintain_job_partitions()',
        'FUNCTION IF EXISTS increment_job_completed(TEXT)',
        'FUNCTION IF EXISTS increment_job_failed(TEXT)',
        'VIEW IF EXISTS jobs_view',
        'FUNCTION IF EXISTS archive_completed_jobs(INTEGER)',
        'TABLE IF EXISTS jobs_archive'
    ]
    LOOP
        CONTINUE WHEN v_archived AND v_drop LIKE '%archive%';
        BEGIN
            EXECUTE 'DROP ' || v_drop;
        EXCEPTION WHEN dependent_objects_still_exist THEN
            RAISE NOTICE 'Not dropped, something depends on it: %', v_drop;
        END;
    END LOOP;
END $$;
