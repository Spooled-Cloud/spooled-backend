-- Webhooks may subscribe to workflow.cancelled.
--
-- The new list holds the old one, so every stored row fits. outgoing_webhooks has a
-- few rows per organization: validating under this lock is a short read.

SET LOCAL lock_timeout = '5s';

ALTER TABLE outgoing_webhooks DROP CONSTRAINT IF EXISTS outgoing_webhook_events_check;
ALTER TABLE outgoing_webhooks
    ADD CONSTRAINT outgoing_webhook_events_check CHECK (
        events <@ ARRAY[
            'job.created',
            'job.started',
            'job.completed',
            'job.failed',
            'job.cancelled',
            'job.deadlettered',
            'job.retried',
            'queue.paused',
            'queue.resumed',
            'worker.registered',
            'worker.deregistered',
            'schedule.triggered',
            'workflow.completed',
            'workflow.failed',
            'workflow.cancelled'
        ]::TEXT[]
    ) NOT VALID;
ALTER TABLE outgoing_webhooks VALIDATE CONSTRAINT outgoing_webhook_events_check;

COMMENT ON COLUMN workflows.announced_completed_at IS
    'completed_at of the last outcome sent as workflow.completed, .failed or .cancelled (scheduler)';
