-- A worker that stopped without signing off holds its place for 90 seconds.
--
-- It was two minutes. On a plan with one worker a restart under a new id had to wait
-- that long. Workers report every 10 to 15 seconds, so 90 seconds still forgive
-- several lost reports. A restart under the same id never had to wait. When a silent
-- worker is marked offline and its jobs are released is a different rule, which stays
-- at two minutes.

SET LOCAL lock_timeout = '5s';

CREATE OR REPLACE FUNCTION worker_counts_toward_cap(p_status TEXT, p_last_heartbeat TIMESTAMPTZ)
RETURNS BOOLEAN AS $$
    SELECT p_status IN ('healthy', 'degraded', 'draining')
        AND p_last_heartbeat > NOW() - INTERVAL '90 seconds';
$$ LANGUAGE sql STABLE;

COMMENT ON FUNCTION worker_counts_toward_cap IS
    'Whether a worker holds a slot of the plan worker cap: healthy, degraded or draining with a heartbeat in the last 90 seconds';

COMMENT ON TABLE dead_letter_queue IS
    'Unused since 0.1.135: a dead-lettered job is a job with the status deadletter';
