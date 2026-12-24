-- A worker id belongs to its organization. `workers.id` was the caller's id and
-- the primary key at once, so the first customer who ran an example with
-- `worker-1` kept the id from all others.
--
-- `id` stays the primary key. It is the caller's id wherever that is free, and
-- `<organization>/<caller's id>` where a worker of another organization has it; a
-- caller's id contains no slash. own_worker_id() gives the caller's id back. It is
-- unique within the organization, and what `jobs.assigned_worker_id` refers to.
--
-- There is no new column, because 0.1.133 reads `SELECT * FROM workers`: its
-- prepared statements would fail beside this version ("cached plan must not change
-- result type"). It also needs the primary key as it is, for ON CONFLICT (id).
--
-- Going back to 0.1.133: start it and forget the workers it cannot see, or their
-- organizations cannot register these ids again once the id is free:
--     DELETE FROM workers WHERE starts_with(id, organization_id || '/');
-- It refuses the ids that another organization uses (409), as it always did.
-- Leave the function and the index in place; the next upgrade continues with them.

SET LOCAL lock_timeout = '5s';

CREATE OR REPLACE FUNCTION own_worker_id(p_organization_id TEXT, p_id TEXT) RETURNS TEXT
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    AS $$
    SELECT CASE WHEN starts_with(p_id, p_organization_id || '/')
                THEN substr(p_id, length(p_organization_id) + 2)
                ELSE p_id END
$$;

COMMENT ON FUNCTION own_worker_id(TEXT, TEXT) IS
    'The id a worker registered with, from workers.organization_id and workers.id';
COMMENT ON COLUMN workers.id IS
    'The worker id, with "<organization_id>/" before it where another organization has the same one: see own_worker_id()';

-- `workers` has one row for each worker of the last week: this is built at once.
CREATE UNIQUE INDEX IF NOT EXISTS uq_workers_own_id
    ON workers (organization_id, own_worker_id(organization_id, id));

-- As in 20261014110000, with the worker found by its organization and its own id.
CREATE OR REPLACE FUNCTION count_worker_job_outcome() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    IF NEW.status = 'completed' THEN
        UPDATE workers
        SET jobs_processed = jobs_processed + 1
        WHERE organization_id = OLD.organization_id
          AND own_worker_id(organization_id, id) = OLD.assigned_worker_id;
    ELSE
        UPDATE workers
        SET jobs_failed = jobs_failed + 1
        WHERE organization_id = OLD.organization_id
          AND own_worker_id(organization_id, id) = OLD.assigned_worker_id;
    END IF;
    RETURN NULL;
END;
$$;
