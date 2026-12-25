-- no-transaction
-- The workflows that ended and are not announced yet, the cancelled ones included.
--
-- The predicate is that of the scheduler's pass every 10 s
-- (ANNOUNCE_WORKFLOW_OUTCOMES_SQL). It takes over from
-- idx_workflows_unannounced_outcome, which knows completed and failed workflows only;
-- servers of the version before find those here as well.
--
-- CONCURRENTLY keeps the table writable. An interrupted build leaves an INVALID index;
-- 20261230100200 rebuilds it.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_workflows_unannounced_end
    ON workflows (completed_at)
    WHERE status IN ('completed', 'failed', 'cancelled')
      AND announced_completed_at IS DISTINCT FROM completed_at;
