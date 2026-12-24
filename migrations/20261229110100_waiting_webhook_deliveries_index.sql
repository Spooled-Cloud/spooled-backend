-- no-transaction
-- The deliveries that wait to be sent, by the webhook (or, for the webhook of a
-- job, the organization) and the time. The senders step from one of these to the
-- next, so the order of the columns matters. The expression is the one in
-- src/outgoing_webhooks/service.rs: change the two together.
--
-- One statement, outside a transaction: CONCURRENTLY keeps the table writable while
-- the index builds. A build that was interrupted leaves an INVALID index, which
-- 20261229110300 rebuilds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_outgoing_webhook_deliveries_waiting
    ON outgoing_webhook_deliveries (COALESCE(webhook_id, organization_id), next_attempt_at)
    WHERE next_attempt_at IS NOT NULL;
