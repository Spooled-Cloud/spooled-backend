-- no-transaction
-- idx_jobs_dead (20261225100400) finds the dead-lettered jobs of an organization
-- as well, and by time.
--
-- CONCURRENTLY, so that no statement waits for the drop. IF EXISTS, so that a drop
-- that was interrupted runs again.
DROP INDEX CONCURRENTLY IF EXISTS idx_jobs_deadletter;
