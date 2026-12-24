-- Validate the checks of 20261225110000 to 20261225110300 for the rows that were
-- there before. This reads the tables under a lock that blocks neither reads nor
-- writes. A row that does not fit leaves its check unvalidated, with a warning:
-- it applies to new and changed rows all the same.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    v_check RECORD;
BEGIN
    FOR v_check IN
        SELECT conrelid::regclass AS table_name, conname
        FROM pg_constraint
        WHERE NOT convalidated
          AND connamespace = current_schema()::regnamespace
          AND conname IN ('workflows_status_check', 'schedule_runs_status_check',
                          'schedules_job_values_check', 'jobs_dependency_mode_check')
    LOOP
        BEGIN
            EXECUTE format('ALTER TABLE %s VALIDATE CONSTRAINT %I',
                           v_check.table_name, v_check.conname);
        EXCEPTION WHEN check_violation THEN
            RAISE WARNING '% is not validated: a row of % does not fit it',
                v_check.conname, v_check.table_name;
        END;
    END LOOP;
END $$;
