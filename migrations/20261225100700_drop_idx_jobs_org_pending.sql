-- no-transaction
-- idx_jobs_active (20261225100200) finds the pending and scheduled jobs of an
-- organization as well.
--
-- CONCURRENTLY, so that no statement waits for the drop. IF EXISTS, so that a drop
-- that was interrupted runs again.
DROP INDEX CONCURRENTLY IF EXISTS idx_jobs_org_pending;
