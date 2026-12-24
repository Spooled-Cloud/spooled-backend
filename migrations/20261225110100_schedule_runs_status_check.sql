-- A schedule run is `completed` or `failed`. The column defaults to `pending`, and
-- `running` is in the API's description of it.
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
    IF EXISTS (SELECT 1 FROM schedule_runs WHERE NOT (status IN ('pending', 'running', 'completed', 'failed'))) THEN
        RAISE WARNING 'schedule_runs_status_check not added: a row of schedule_runs does not fit it';
    ELSIF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'schedule_runs_status_check' AND conrelid = 'schedule_runs'::regclass
    ) THEN
        FOR v_try IN 1..20 LOOP
            BEGIN
                ALTER TABLE schedule_runs ADD CONSTRAINT schedule_runs_status_check
                    CHECK (status IN ('pending', 'running', 'completed', 'failed')) NOT VALID;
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
