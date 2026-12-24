-- `outgoing_webhook_deliveries` becomes the queue of outgoing webhooks: a delivery
-- is stored before it is sent, so a restart loses none.
--
-- next_attempt_at   when a server sends it (again); NULL: not by itself. NULL for
--                   every row that exists and for all that 0.1.133 writes, which
--                   goes on sending its own from memory.
-- manual_attempts   how many of `attempts` somebody asked for; they do not use up
--                   the planned ones.
-- organization_id, url, secret
--                   for the webhook a job carries, which has no row in
--                   outgoing_webhooks and therefore no webhook_id. Such a row is
--                   deleted when it is settled.
--
-- outgoing_webhook_health: since when the deliveries of a webhook have failed, and
-- why the server switched it off. A table of its own, because 0.1.133 reads
-- `SELECT * FROM outgoing_webhooks` for every event: its prepared statements would
-- fail beside this version ("cached plan must not change result type"), and it
-- would drop the events. Of outgoing_webhook_deliveries it reads `*` only for a
-- retry by hand.
--
-- All of this only changes the catalog. The constraints are validated in
-- 20261229110300, without blocking anybody.
--
-- Going back to 0.1.133: it does not send what is waiting here. Start it, then
--     DELETE FROM outgoing_webhook_deliveries WHERE webhook_id IS NULL;
--     UPDATE outgoing_webhook_deliveries SET status = 'failed', next_attempt_at = NULL
--         WHERE next_attempt_at IS NOT NULL;
-- The rows can be retried by hand then, and a later upgrade does not send them
-- days late. Leave this structure in place.

SET LOCAL lock_timeout = '5s';

ALTER TABLE outgoing_webhook_deliveries
    ADD COLUMN IF NOT EXISTS next_attempt_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS manual_attempts INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS organization_id TEXT,
    ADD COLUMN IF NOT EXISTS url TEXT,
    ADD COLUMN IF NOT EXISTS secret TEXT,
    ALTER COLUMN webhook_id DROP NOT NULL;

ALTER TABLE outgoing_webhook_deliveries
    DROP CONSTRAINT IF EXISTS outgoing_webhook_deliveries_organization_id_fkey,
    DROP CONSTRAINT IF EXISTS outgoing_webhook_deliveries_target_check;
ALTER TABLE outgoing_webhook_deliveries
    ADD CONSTRAINT outgoing_webhook_deliveries_organization_id_fkey
        FOREIGN KEY (organization_id) REFERENCES organizations (id) ON DELETE CASCADE NOT VALID,
    ADD CONSTRAINT outgoing_webhook_deliveries_target_check
        CHECK (webhook_id IS NOT NULL OR (organization_id IS NOT NULL AND url IS NOT NULL)) NOT VALID;

CREATE TABLE IF NOT EXISTS outgoing_webhook_health (
    webhook_id TEXT PRIMARY KEY REFERENCES outgoing_webhooks (id) ON DELETE CASCADE,
    failing_since TIMESTAMPTZ,
    disabled_reason TEXT
);

COMMENT ON COLUMN outgoing_webhook_deliveries.next_attempt_at IS
    'When a server sends it (again). NULL: not by itself';
COMMENT ON COLUMN outgoing_webhook_deliveries.manual_attempts IS
    'How many of attempts were asked for by hand';
COMMENT ON COLUMN outgoing_webhook_deliveries.organization_id IS
    'Only for the webhook a job carries (webhook_id is NULL)';
COMMENT ON TABLE outgoing_webhook_health IS
    'Webhooks whose deliveries fail or have failed. No row: no trouble so far';
COMMENT ON COLUMN outgoing_webhook_health.failing_since IS
    'When the current streak of failed deliveries began. 0.1.133 does not reset it: meaningless while outgoing_webhooks.failure_count is 0';
COMMENT ON COLUMN outgoing_webhook_health.disabled_reason IS
    'Why the server switched the webhook off';
