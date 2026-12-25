-- no-transaction
-- No statement orders the pending jobs of a whole organization by priority: a claim
-- reads one queue through idx_jobs_ready (idx_jobs_claim in older versions), and the
-- lists read idx_jobs_org_created or idx_jobs_org_queue_status. Every new and every
-- claimed job had to keep this index up to date.
--
-- CONCURRENTLY, so that no statement waits for the drop. IF EXISTS, so that a drop
-- that was interrupted runs again.
DROP INDEX CONCURRENTLY IF EXISTS idx_jobs_priority;
