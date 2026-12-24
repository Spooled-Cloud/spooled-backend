-- no-transaction
-- For the cascade when an organization is deleted. Only the few waiting webhooks of
-- jobs have an organization_id. Interrupted builds: see 20261229110300.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_outgoing_webhook_deliveries_org
    ON outgoing_webhook_deliveries (organization_id)
    WHERE organization_id IS NOT NULL;
