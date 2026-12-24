-- no-transaction
-- The active jobs of an organization by queue and status.
--
-- The active-jobs limit is checked on every enqueue, and the dashboard and the
-- metrics count the same jobs. They went through idx_jobs_org_queue_status, which
-- also holds every finished job of the organization, and Postgres 16 and older
-- read all of its entries to find the few active ones.
--
-- One statement, outside a transaction: CONCURRENTLY keeps `jobs` writable while
-- the index builds. A build that was interrupted leaves an INVALID index, which
-- 20261225100500 rebuilds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_jobs_active
    ON jobs (organization_id, queue_name, status)
    WHERE status IN ('pending', 'processing', 'scheduled');
