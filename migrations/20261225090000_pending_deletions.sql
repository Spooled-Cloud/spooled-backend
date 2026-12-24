-- Deletions that are too large for one request.
--
-- DELETE /queues/{name}?delete_jobs=true and the deletion of an organization
-- removed every row in one transaction inside a request that is cut off after
-- 30 seconds. With some hundred thousand jobs it never finished: the caller got
-- a 408, everything was rolled back, and a repeat did the same again.
--
-- Such a deletion is now written down here, together with what makes it
-- harmless at once (the queue is paused, the organization is retired), and the
-- rows go in small batches. A server that stops in between leaves the row, and
-- the scheduler of the next one carries on. The row goes with the last batch.

SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS pending_deletions (
    id TEXT PRIMARY KEY DEFAULT gen_random_uuid()::TEXT,
    organization_id TEXT NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    -- NULL: the whole organization.
    queue_name TEXT,
    -- A queue's jobs are deleted up to this created_at. Later ones were
    -- enqueued after the request and stay.
    jobs_until TIMESTAMPTZ,
    requested_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Set by every batch: an old one means that nobody works on it any more.
    worked_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_pending_deletions_target
    ON pending_deletions (organization_id, COALESCE(queue_name, ''));
