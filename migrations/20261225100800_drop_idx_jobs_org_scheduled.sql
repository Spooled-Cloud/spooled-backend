-- no-transaction
-- Only the scheduler's activation read it, from end to end every five seconds.
-- idx_jobs_due (20261225100100) gives it the due jobs, also to the statement of
-- the version before this one.
--
-- CONCURRENTLY, so that no statement waits for the drop. IF EXISTS, so that a drop
-- that was interrupted runs again.
DROP INDEX CONCURRENTLY IF EXISTS idx_jobs_org_scheduled;
