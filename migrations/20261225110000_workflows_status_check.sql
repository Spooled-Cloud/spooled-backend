-- A workflow has one of the five statuses the code knows. One with any other
-- would neither run, nor finish, nor be removed by retention.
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
    IF EXISTS (SELECT 1 FROM workflows WHERE NOT (status IN ('pending', 'running', 'completed', 'failed', 'cancelled'))) THEN
        RAISE WARNING 'workflows_status_check not added: a row of workflows does not fit it';
    ELSIF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'workflows_status_check' AND conrelid = 'workflows'::regclass
    ) THEN
        FOR v_try IN 1..20 LOOP
            BEGIN
                ALTER TABLE workflows ADD CONSTRAINT workflows_status_check
                    CHECK (status IN ('pending', 'running', 'completed', 'failed', 'cancelled')) NOT VALID;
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
