-- Rebuild the indexes of 20261225100000 to 20261225100400 whose concurrent build
-- was interrupted (a server that was stopped in the middle of it). Such a build
-- leaves an INVALID index, which IF NOT EXISTS skips on the next start and the
-- planner never uses. Where every build succeeded this does nothing; a rebuild
-- blocks `jobs` for readers and writers while it runs (under a second at
-- 250,000 rows).

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    v_index RECORD;
BEGIN
    FOR v_index IN
        SELECT c.relname, pg_get_indexdef(i.indexrelid) AS definition
        FROM pg_index i
        JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = current_schema()
          AND NOT i.indisvalid
          AND c.relname IN ('idx_jobs_ready', 'idx_jobs_due', 'idx_jobs_active',
                            'idx_jobs_finished', 'idx_jobs_dead')
    LOOP
        EXECUTE format('DROP INDEX %I', v_index.relname);
        EXECUTE v_index.definition;
    END LOOP;
END $$;
