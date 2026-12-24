-- no-transaction
-- The completed and cancelled jobs of an organization by the time they finished.
--
-- Retention looks for the ones past their organization's limit every five
-- minutes. Without an index on completed_at it read every finished job of every
-- organization to find that nothing was due. The dashboard's last hour and last
-- day are a range of this index as well.
--
-- One statement, outside a transaction: CONCURRENTLY keeps `jobs` writable while
-- the index builds. A build that was interrupted leaves an INVALID index, which
-- 20261225100500 rebuilds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_jobs_finished
    ON jobs (organization_id, completed_at)
    WHERE status IN ('completed', 'cancelled');
