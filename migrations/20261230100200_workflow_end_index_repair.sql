-- Rebuild idx_workflows_unannounced_end if its concurrent build was interrupted
-- (a server that was stopped in the middle of it): IF NOT EXISTS skips the INVALID
-- index on the next start. Where the build succeeded this does nothing; a rebuild
-- blocks writes to `workflows` while it runs.

SET LOCAL lock_timeout = '5s';

DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relname = 'idx_workflows_unannounced_end'
          AND n.nspname = current_schema()
          AND NOT i.indisvalid
    ) THEN
        DROP INDEX idx_workflows_unannounced_end;
        CREATE INDEX idx_workflows_unannounced_end
            ON workflows (completed_at)
            WHERE status IN ('completed', 'failed', 'cancelled')
              AND announced_completed_at IS DISTINCT FROM completed_at;
    END IF;
END $$;
