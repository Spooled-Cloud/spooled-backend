-- no-transaction
-- idx_workflows_unannounced_end (20261230100100) serves the pass of this version and
-- that of the version before.
--
-- CONCURRENTLY, so that no statement waits for the drop. IF EXISTS, so that a drop
-- that was interrupted runs again.
DROP INDEX CONCURRENTLY IF EXISTS idx_workflows_unannounced_outcome;
