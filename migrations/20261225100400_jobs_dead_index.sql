-- no-transaction
-- The failed and dead-lettered jobs of an organization by the time they failed
-- (updated_at: a dead-lettered job has no completed_at), for retention and for
-- the dashboard. It replaces idx_jobs_deadletter, which 20261225100600 drops.
--
-- One statement, outside a transaction: CONCURRENTLY keeps `jobs` writable while
-- the index builds. A build that was interrupted leaves an INVALID index, which
-- 20261225100500 rebuilds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_jobs_dead
    ON jobs (organization_id, updated_at, status)
    WHERE status IN ('failed', 'deadletter');
