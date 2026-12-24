-- Rebuild the indexes of 20261229110100 and 20261229110200 when their concurrent
-- build was interrupted (see 20261225100500), and validate the constraints of
-- 20261229110000. Validating reads the table once and lets everybody write.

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
          AND c.relname IN ('idx_outgoing_webhook_deliveries_waiting',
                            'idx_outgoing_webhook_deliveries_org')
    LOOP
        EXECUTE format('DROP INDEX %I', v_index.relname);
        EXECUTE v_index.definition;
    END LOOP;
END $$;

ALTER TABLE outgoing_webhook_deliveries
    VALIDATE CONSTRAINT outgoing_webhook_deliveries_organization_id_fkey;
ALTER TABLE outgoing_webhook_deliveries
    VALIDATE CONSTRAINT outgoing_webhook_deliveries_target_check;

-- By webhook and `status = 'pending'`; no statement ever read it.
DROP INDEX IF EXISTS idx_outgoing_webhook_deliveries_status;
