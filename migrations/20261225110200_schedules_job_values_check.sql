-- The priority and timeout a schedule gives its jobs are in the range `jobs`
-- accepts. The API checks them; a value written past it was stored, and then
-- every fire of the schedule failed.
--
-- Checked first and skipped with a warning when a row does not fit, so that data
-- somebody changed by hand never keeps a server from starting. NOT VALID: the
-- lock on the table is held for a moment only. 20261225110400 validates.
--
-- That lock excludes readers too, and while it waits for a transaction that is
-- open on the table, everybody who comes later waits behind it. So it is asked
-- for in short tries, with a pause for the others in between.

SET LOCAL lock_timeout = '500ms';

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM schedules WHERE NOT (priority BETWEEN -100 AND 100 AND timeout_seconds BETWEEN 1 AND 86400)) THEN
        RAISE WARNING 'schedules_job_values_check not added: a row of schedules does not fit it';
    ELSIF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'schedules_job_values_check' AND conrelid = 'schedules'::regclass
    ) THEN
        FOR v_try IN 1..20 LOOP
            BEGIN
                ALTER TABLE schedules ADD CONSTRAINT schedules_job_values_check
                    CHECK (priority BETWEEN -100 AND 100 AND timeout_seconds BETWEEN 1 AND 86400) NOT VALID;
                EXIT;
            EXCEPTION WHEN lock_not_available THEN
                IF v_try = 20 THEN
                    RAISE;
                END IF;
                PERFORM pg_sleep(1);
            END;
        END LOOP;
    END IF;
END $$;
