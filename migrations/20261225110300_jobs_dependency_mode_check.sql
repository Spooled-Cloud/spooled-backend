-- A job waits for `all` or `any` of its dependencies. NULL, which passes a check,
-- means `all`.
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
    IF EXISTS (SELECT 1 FROM jobs WHERE NOT (dependency_mode IN ('all', 'any'))) THEN
        RAISE WARNING 'jobs_dependency_mode_check not added: a row of jobs does not fit it';
    ELSIF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'jobs_dependency_mode_check' AND conrelid = 'jobs'::regclass
    ) THEN
        FOR v_try IN 1..20 LOOP
            BEGIN
                ALTER TABLE jobs ADD CONSTRAINT jobs_dependency_mode_check
                    CHECK (dependency_mode IN ('all', 'any')) NOT VALID;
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
