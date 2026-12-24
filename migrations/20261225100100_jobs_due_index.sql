-- no-transaction
-- The delayed jobs by the time they are due, for the scheduler's activation and
-- for the claims, which take a due job that is not activated yet. With the time
-- first, both read only what is due; the organization and the queue behind it
-- let a claim skip the due jobs of others without a look at their rows.
--
-- One statement, outside a transaction: CONCURRENTLY keeps `jobs` writable while
-- the index builds. A build that was interrupted leaves an INVALID index, which
-- 20261225100500 rebuilds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_jobs_due
    ON jobs (scheduled_at, organization_id, queue_name)
    WHERE status = 'scheduled';
