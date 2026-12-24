//! The one statement behind every claim, over REST and gRPC.

use crate::models::columns;

/// Take the next jobs of a queue: `$1` worker id, `$2` lease id, `$3`
/// organization, `$4` queue, `$5` how many, `$6` lease length in seconds.
/// `$lease` makes the lease id from `$2`; `$only` is one more condition on `jobs`.
///
/// It reads what it can take and nothing else. The conditions and the order of
/// `ready` are those of the partial index `idx_jobs_ready`, and those of `due`
/// belong to `idx_jobs_due` (migrations 20261225100000 and 20261225100100): the
/// planner uses a partial index only when the statement repeats its predicate,
/// so change them together. Both waiting states used to share one index, whose
/// head filled up with delayed jobs and blocked workflow steps; every poll of
/// every worker read all of them again.
///
/// A delayed job becomes `pending` within a second of its time (the scheduler's
/// activation). `due` takes the ones that are not yet, when nothing else waits:
/// a delay ends on time, whatever the scheduler is doing.
///
/// Times come from the database clock, which every later check of the lease
/// uses. The application's was read before the wait for a connection, and on a
/// host whose clock is behind a short lease was over when it was granted.
///
/// Nothing is taken from a queue that is being deleted: its jobs would vanish
/// under the worker. The queue is paused as well, but a server of a version
/// before deletions can resume it.
macro_rules! claim_sql {
    ($lease:literal, $only:literal) => {
        concat!(
            r#"
            WITH ready AS (
                SELECT id AS ready_id
                FROM jobs
                WHERE organization_id = $3
                  AND queue_name = $4
                  AND status = 'pending'
                  AND dependencies_met IS NOT FALSE
                  AND (scheduled_at IS NULL OR scheduled_at <= NOW())
                  AND (expires_at IS NULL OR expires_at > NOW())
                  AND NOT EXISTS (
                      SELECT 1 FROM pending_deletions
                      WHERE organization_id = $3 AND queue_name = $4
                  )
                  "#,
            $only,
            r#"
                ORDER BY priority DESC, created_at ASC
                LIMIT $5
                FOR UPDATE SKIP LOCKED
            ),
            due AS (
                SELECT id AS due_id
                FROM jobs
                WHERE organization_id = $3
                  AND queue_name = $4
                  AND status = 'scheduled'
                  AND scheduled_at <= NOW()
                  AND dependencies_met IS NOT FALSE
                  AND (expires_at IS NULL OR expires_at > NOW())
                  AND NOT EXISTS (
                      SELECT 1 FROM pending_deletions
                      WHERE organization_id = $3 AND queue_name = $4
                  )
                  "#,
            $only,
            r#"
                ORDER BY priority DESC, created_at ASC
                LIMIT $5 - (SELECT COUNT(*) FROM ready)
                FOR UPDATE SKIP LOCKED
            ),
            claimed AS (
                UPDATE jobs
                SET
                    status = 'processing',
                    assigned_worker_id = $1,
                    lease_id = "#,
            $lease,
            r#",
                    lease_expires_at = NOW() + make_interval(secs => $6::INT),
                    -- The granted length, so a renewal that names none keeps it.
                    lease_duration_secs = $6::INT,
                    started_at = NOW(),
                    updated_at = NOW()
                WHERE id = ANY(ARRAY(
                    SELECT ready_id FROM ready UNION ALL SELECT due_id FROM due
                ))
                RETURNING "#,
            columns!(jobs),
            r#"
            )
            SELECT "#,
            columns!(jobs),
            r#"
            FROM claimed
            ORDER BY priority DESC, created_at ASC
            "#
        )
    };
}

/// The condition of a job that a worker could take now, delayed jobs aside.
macro_rules! ready_jobs {
    () => {
        "status = 'pending' \
         AND dependencies_met IS NOT FALSE \
         AND (scheduled_at IS NULL OR scheduled_at <= NOW()) \
         AND (expires_at IS NULL OR expires_at > NOW())"
    };
}
pub(crate) use ready_jobs;

/// Since when such a job could be taken: a delayed one since its `scheduled_at`,
/// a step that waited for another job since its release, which is the last change
/// of a job that still waits. Its age counted from `created_at` said that
/// something was late when nothing was.
macro_rules! ready_since {
    () => {
        "GREATEST(created_at, scheduled_at, \
                  CASE WHEN workflow_id IS NOT NULL OR parent_job_id IS NOT NULL \
                       THEN updated_at END)"
    };
}
pub(crate) use ready_since;

/// `POST /jobs/claim`, which has looked at the queue's pause before. Each job
/// of the batch gets its own lease id.
pub const CLAIM_BATCH_SQL: &str = claim_sql!("$2 || '-' || id", "");

/// A claim that finds nothing in a paused queue.
pub const CLAIM_UNPAUSED_SQL: &str = claim_sql!(
    "$2",
    "AND NOT EXISTS (
        SELECT 1 FROM queue_config qc
        WHERE qc.organization_id = $3 AND qc.queue_name = $4 AND qc.enabled = FALSE
    )"
);

/// [`CLAIM_UNPAUSED_SQL`] for a stream that stays open: only while the API key
/// `$7` is active and covers the queue, and its organization exists.
pub const CLAIM_FOR_KEY_SQL: &str = claim_sql!(
    "$2",
    "AND EXISTS (
        SELECT 1
        FROM api_keys k
        INNER JOIN organizations o ON o.id = k.organization_id
        WHERE k.id = $7
          AND k.organization_id = jobs.organization_id
          AND k.is_active = TRUE
          AND (k.expires_at IS NULL OR k.expires_at > NOW())
          AND o.plan_tier <> 'deleted'
          AND queue_in_key_scope(jobs.queue_name, k.queues)
    )
    AND NOT EXISTS (
        SELECT 1 FROM queue_config qc
        WHERE qc.organization_id = $3 AND qc.queue_name = $4 AND qc.enabled = FALSE
    )"
);
