-- no-transaction
-- The jobs a worker can take, in the order it takes them.
--
-- idx_jobs_claim (20261013100000) holds every `pending` and `scheduled` job of a
-- queue. Jobs for tomorrow, retries in their backoff and workflow steps that
-- wait for another step stand at its head, and every poll of every worker read
-- all of them and threw them away: with 100,000 jobs scheduled for the next day
-- an empty claim read 7,300 pages (38 ms). This index holds only what is ready,
-- and the same claim reads 10 pages (under 1 ms).
--
-- The claims repeat this predicate (src/queue/claim.rs): change them together.
-- idx_jobs_claim stays for now, as servers of the version before this one may
-- still be running and claim through it.
--
-- One statement, outside a transaction: CONCURRENTLY keeps `jobs` writable while
-- the index builds. A build that was interrupted leaves an INVALID index, which
-- 20261225100500 rebuilds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_jobs_ready
    ON jobs (organization_id, queue_name, priority DESC, created_at ASC)
    WHERE status = 'pending' AND dependencies_met IS NOT FALSE;
