//! Queue module for Spooled Backend
//!
//! This module contains the core queue management functionality.

use std::sync::Arc;

use anyhow::Result;
use sqlx::PgPool;
use tracing::{debug, info, instrument, warn};
use uuid::Uuid;

pub mod claim;
pub mod settle;

pub use self::claim::CLAIM_BATCH_SQL;
use self::settle::{HeldLease, Settled};
use crate::models::Job;

/// Outcome of a worker-scoped job operation (complete / fail / heartbeat).
///
/// This lets callers distinguish "the lease is lost" (client should stop
/// working — HTTP 409 LEASE_EXPIRED / gRPC FAILED_PRECONDITION) from "job
/// missing" (HTTP 404 NOT_FOUND / gRPC NOT_FOUND).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerOpOutcome {
    /// The row was updated successfully.
    Ok,
    /// The caller's lease ran out, or the job has moved on since: requeued,
    /// dead-lettered, or finished by the worker that claimed it next.
    LeaseExpired,
    /// The lease is still live, but the caller's `lease_id` is not the job's
    /// current lease — it was superseded by a newer claim, or is simply wrong.
    /// Reported with the same `LEASE_EXPIRED` code (the worker no longer holds
    /// the job) but a message that does not claim a timeout.
    LeaseMismatch,
    /// This worker settled the job under this lease in another way (a `fail` or
    /// a renewal after its `complete`). Carries the job's status.
    AlreadyFinished(String),
    /// No such job in the organization and the key's queues, or the lease is
    /// presented with another worker's id.
    NotOwned,
}

/// Outcome of a `fail_by_worker` call.
#[derive(Debug, Clone)]
pub struct FailByWorkerOutcome {
    pub outcome: WorkerOpOutcome,
    /// Whether the failed job was rescheduled (`true`) or moved to
    /// dead-letter (`false`). Undefined when `outcome != Ok`.
    pub will_retry: bool,
    /// New status of the job (`"scheduled"` for a retry, or `"deadletter"`) when
    /// `outcome == Ok`.
    pub new_status: Option<String>,
}

/// The job that already holds an idempotency key, found after an
/// `INSERT ... ON CONFLICT DO NOTHING` that inserted nothing.
#[derive(Debug, sqlx::FromRow)]
pub struct IdempotentReplay {
    pub id: String,
    pub queue_name: String,
    pub status: String,
    /// Whether the caller's key scope (`None` = every queue) covers its queue.
    pub in_scope: bool,
}

/// Look up the job holding `key` in `org_id` for an idempotent replay.
///
/// Every enqueue path inserts with `ON CONFLICT ... DO NOTHING` and calls this
/// when nothing was inserted. They used `DO UPDATE SET updated_at = NOW()` to
/// get the existing id back, which rewrote `updated_at` of jobs that had
/// long finished (the `jobs_updated_at` trigger stamps every update), and
/// retention, the dashboard's `failed_24h` and DLQ purge `older_than` age
/// finished jobs by it (CORE-7). Run as its own statement, so under READ
/// COMMITTED it sees a conflicting insert that committed after the INSERT's
/// snapshot. `FOR KEY SHARE` keeps the row from being deleted until the
/// caller's transaction ends without blocking status changes or writing it.
pub async fn find_idempotent_replay<'e, E>(
    executor: E,
    org_id: &str,
    key: &str,
    scope: Option<&[String]>,
) -> Result<Option<IdempotentReplay>, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_as(
        "SELECT id, queue_name, status, queue_in_key_scope(queue_name, $3::TEXT[]) AS in_scope \
         FROM jobs WHERE organization_id = $1 AND idempotency_key = $2 FOR KEY SHARE",
    )
    .bind(org_id)
    .bind(key)
    .bind(scope)
    .fetch_optional(executor)
    .await
}

/// Append a `job_history` event: the row `GET /jobs/{id}/history` reads.
/// REST writes it through [`QueueManager`]'s claim, complete and fail; gRPC
/// `Dequeue`, `StreamJobs`, `ProcessJobs`, `Complete` and `Fail` call this
/// directly (NP-5: they wrote none, so a job run over gRPC had an empty
/// history). `details` gets the job's `organization_id`. Best-effort: a
/// failure is logged and the operation it records stands.
pub async fn record_job_history(
    pool: &PgPool,
    job_id: &str,
    event_type: &str,
    details: serde_json::Value,
) {
    let result = sqlx::query(
        r#"
        INSERT INTO job_history (id, job_id, event_type, details, created_at)
        SELECT
            gen_random_uuid()::TEXT,
            $1,
            $2,
            jsonb_set($3::jsonb, '{organization_id}', to_jsonb(j.organization_id)),
            NOW()
        FROM jobs j WHERE j.id = $1
        "#,
    )
    .bind(job_id)
    .bind(event_type)
    .bind(&details)
    .execute(pool)
    .await;

    if let Err(e) = result {
        warn!(
            job_id = %job_id,
            event_type = %event_type,
            error = %e,
            "Failed to record job history - continuing with main operation"
        );
    }
}

/// Append the same `job_history` event for several jobs, in the transaction that
/// changed them.
pub async fn record_job_events(
    conn: &mut sqlx::PgConnection,
    job_ids: &[String],
    event_type: &str,
    details: serde_json::Value,
) -> Result<(), sqlx::Error> {
    if job_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        r#"
        INSERT INTO job_history (id, job_id, event_type, details, created_at)
        SELECT
            gen_random_uuid()::TEXT,
            id,
            $2,
            $3::jsonb || jsonb_build_object('organization_id', organization_id),
            NOW()
        FROM jobs WHERE id = ANY($1)
        "#,
    )
    .bind(job_ids)
    .bind(event_type)
    .bind(details)
    .execute(conn)
    .await?;
    Ok(())
}

/// The history row of a reported failure: `retry_scheduled` for a retry,
/// `cancelled` for a step of a cancelled workflow, else `deadlettered`. `source`
/// names the protocol when it is not REST.
pub async fn record_failure(
    pool: &PgPool,
    job_id: &str,
    failed: &settle::FailedJob,
    error: &str,
    source: Option<&str>,
) {
    let (event, mut details) = if failed.will_retry() {
        (
            "retry_scheduled",
            serde_json::json!({
                "error": error,
                "retry_count": failed.retry_count,
                "next_run": failed.scheduled_at.map(|at| at.to_rfc3339()),
            }),
        )
    } else if failed.status == "cancelled" {
        (
            "cancelled",
            serde_json::json!({
                "error": error,
                "retry_count": failed.retry_count,
                "reason": WORKFLOW_CANCELLED,
            }),
        )
    } else {
        (
            "deadlettered",
            serde_json::json!({"error": error, "total_retries": failed.retry_count}),
        )
    };
    if let Some(source) = source {
        details["source"] = source.into();
    }
    record_job_history(pool, job_id, event, details).await;
}

/// A job that lost its worker and waits again, or, as a step of a cancelled
/// workflow, was cancelled.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RequeuedJob {
    pub id: String,
    pub organization_id: String,
    pub queue_name: String,
    pub workflow_id: Option<String>,
    pub status: String,
}

/// Cancel those of these waiting jobs whose workflow was cancelled, and return
/// their ids. Call it in the transaction that put them back into the queue.
///
/// Cancelling a workflow leaves a step that is running alone. When that attempt
/// failed or lost its worker the step was run again, up to its last retry, in a
/// workflow somebody had stopped.
///
/// The workflows are locked before they are looked at: a cancel that is under
/// way comes first and is seen here, or it waits and finds the step in the queue.
/// Jobs before workflows, as for a step that ends.
pub async fn cancel_steps_of_cancelled_workflows(
    conn: &mut sqlx::PgConnection,
    job_ids: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query(
        "SELECT 1 FROM workflows \
         WHERE id IN (SELECT workflow_id FROM jobs WHERE id = ANY($1)) ORDER BY id FOR UPDATE",
    )
    .bind(job_ids)
    .execute(&mut *conn)
    .await?;
    sqlx::query_scalar(
        r#"
        UPDATE jobs
        SET status = 'cancelled', completed_at = NOW(), updated_at = NOW()
        WHERE id = ANY($1)
          AND status IN ('pending', 'scheduled')
          AND EXISTS (
              SELECT 1 FROM workflows w WHERE w.id = jobs.workflow_id AND w.status = 'cancelled'
          )
        RETURNING id
        "#,
    )
    .bind(job_ids)
    .fetch_all(&mut *conn)
    .await
}

/// The second half of every sweep that takes jobs from a worker that is gone, in
/// its transaction: cancel the steps of cancelled workflows among them, and
/// write the history of all.
pub async fn finish_requeue(
    conn: &mut sqlx::PgConnection,
    jobs: &mut [RequeuedJob],
    error: &str,
) -> Result<(), sqlx::Error> {
    if jobs.is_empty() {
        return Ok(());
    }
    let steps: Vec<String> = jobs
        .iter()
        .filter(|job| job.workflow_id.is_some())
        .map(|job| job.id.clone())
        .collect();
    if !steps.is_empty() {
        let cancelled = cancel_steps_of_cancelled_workflows(&mut *conn, &steps).await?;
        for job in jobs.iter_mut().filter(|job| cancelled.contains(&job.id)) {
            job.status = "cancelled".to_string();
        }
    }
    let ids: Vec<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
    sqlx::query(
        r#"
        INSERT INTO job_history (id, job_id, event_type, details, created_at)
        SELECT
            gen_random_uuid()::TEXT,
            id,
            CASE WHEN status = 'cancelled' THEN 'cancelled' ELSE 'retry_scheduled' END,
            jsonb_build_object(
                'error', $2::TEXT, 'retry_count', retry_count, 'organization_id', organization_id
            ) || CASE WHEN status = 'cancelled' THEN jsonb_build_object('reason', $3::TEXT)
                      ELSE '{}'::JSONB END,
            NOW()
        FROM jobs WHERE id = ANY($1)
        "#,
    )
    .bind(ids)
    .bind(error)
    .bind(WORKFLOW_CANCELLED)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Why a step is cancelled that nobody asked to cancel by itself, in its history.
const WORKFLOW_CANCELLED: &str = "Its workflow was cancelled";

/// Release jobs whose worker is deregistering, and return them.
///
/// A live lease means the process may still be inside the handler. The worker
/// SDKs call deregister only after their own drain, but an operator can
/// deregister while a handler is in flight. Clearing that lease made the job
/// claimable immediately, the in-flight complete then missed, and a second
/// worker ran the same payload. The offline-worker sweep already refuses to
/// release a live lease for that reason. Only an expired lease (or a row that
/// never had one) is returned to the queue here, and that counts as a retry
/// with a history row. A still-valid lease stays owned until it expires and
/// the lease-recovery sweep takes it.
pub async fn release_jobs_for_deregistered_worker(
    pool: &PgPool,
    worker_id: &str,
    organization_id: &str,
) -> Result<Vec<RequeuedJob>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let mut released: Vec<RequeuedJob> = sqlx::query_as(
        r#"
        UPDATE jobs
        SET
            status = 'pending',
            assigned_worker_id = NULL,
            lease_id = NULL,
            lease_expires_at = NULL,
            retry_count = retry_count + 1,
            last_error = 'Worker deregistered',
            updated_at = NOW()
        WHERE assigned_worker_id = $1
          AND organization_id = $2
          AND status = 'processing'
          AND retry_count < max_retries
          -- Same live-lease guard as the offline-worker sweep.
          AND (lease_expires_at IS NULL OR lease_expires_at <= NOW())
        RETURNING id, organization_id, queue_name, workflow_id, status
        "#,
    )
    .bind(worker_id)
    .bind(organization_id)
    .fetch_all(&mut *tx)
    .await?;
    finish_requeue(&mut tx, &mut released, "Worker deregistered").await?;
    tx.commit().await?;
    Ok(released)
}

/// Claims jobs and settles them for the worker that holds their lease.
#[derive(Clone)]
pub struct QueueManager {
    db: Arc<PgPool>,
}

impl QueueManager {
    /// Create a new queue manager
    pub fn new(db: Arc<PgPool>) -> Self {
        Self { db }
    }

    /// Minimum lease duration (5 seconds)
    const MIN_LEASE_DURATION_SECS: i64 = 5;

    /// Maximum lease duration (1 hour)
    const MAX_LEASE_DURATION_SECS: i64 = 3600;

    /// Maximum batch size for dequeue
    const MAX_BATCH_SIZE: i32 = 100;

    /// Dequeue multiple jobs in a single query using FOR UPDATE SKIP LOCKED
    ///
    /// One database round-trip claims all of them.
    #[instrument(
        name = "queue.dequeue_batch",
        skip(self),
        fields(
            org_id = %org_id,
            queue_name = %queue_name,
            worker_id = %worker_id,
            batch_size = %batch_size
        )
    )]
    pub async fn dequeue_batch(
        &self,
        org_id: &str,
        queue_name: &str,
        worker_id: &str,
        lease_duration_secs: i64,
        batch_size: i32,
    ) -> Result<Vec<Job>, sqlx::Error> {
        // Bound lease duration and batch size
        let safe_lease_duration =
            lease_duration_secs.clamp(Self::MIN_LEASE_DURATION_SECS, Self::MAX_LEASE_DURATION_SECS);
        let safe_batch_size = batch_size.clamp(1, Self::MAX_BATCH_SIZE);

        // Check if queue is paused before dequeuing
        let queue_enabled: Option<(bool,)> = sqlx::query_as(
            "SELECT enabled FROM queue_config WHERE organization_id = $1 AND queue_name = $2",
        )
        .bind(org_id)
        .bind(queue_name)
        .fetch_optional(&*self.db)
        .await?;

        if let Some((enabled,)) = queue_enabled {
            if !enabled {
                debug!(queue = %queue_name, "Queue is paused, skipping dequeue");
                return Ok(Vec::new());
            }
        }

        // Use CTE to select and update multiple jobs atomically
        // Each job gets the same lease_id prefix with a unique suffix
        let lease_id_prefix = Uuid::new_v4().to_string();

        let jobs: Vec<Job> = sqlx::query_as(CLAIM_BATCH_SQL)
            .bind(worker_id)
            .bind(&lease_id_prefix)
            .bind(org_id)
            .bind(queue_name)
            .bind(safe_batch_size)
            .bind(safe_lease_duration as i32)
            .fetch_all(&*self.db)
            .await?;

        // One statement for all of them. The claim stands if it fails.
        let claimed: Vec<&str> = jobs.iter().map(|job| job.id.as_str()).collect();
        if !claimed.is_empty() {
            let recorded = sqlx::query(
                r#"
                INSERT INTO job_history (id, job_id, event_type, details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    id,
                    'processing',
                    jsonb_build_object(
                        'worker_id', $2::TEXT,
                        'lease_id', $3::TEXT || '-' || id,
                        'batch_claim', TRUE,
                        'organization_id', organization_id
                    ),
                    NOW()
                FROM jobs WHERE id = ANY($1)
                "#,
            )
            .bind(&claimed)
            .bind(worker_id)
            .bind(&lease_id_prefix)
            .execute(&*self.db)
            .await;
            if let Err(e) = recorded {
                warn!(error = %e, "Failed to record the history of claimed jobs");
            }
        }

        if !jobs.is_empty() {
            info!(
                count = jobs.len(),
                queue = %queue_name,
                worker_id = %worker_id,
                "Batch dequeued jobs"
            );
        }

        Ok(jobs)
    }

    /// Complete a job for the worker that holds `lease`, in one transaction with
    /// the release of its dependents. The preferred entry point for handlers:
    /// see [`settle::complete`] for what comes back.
    #[instrument(
        name = "queue.complete_leased",
        skip(self, lease, result),
        fields(job_id = %lease.job_id, worker_id = %lease.worker_id, org_id = %lease.org_id)
    )]
    pub async fn complete_leased(
        &self,
        lease: HeldLease<'_>,
        result: Option<&serde_json::Value>,
    ) -> Result<Settled<settle::CompletedJob>, sqlx::Error> {
        let result = result.map(crate::models::result_text);
        let settled = settle::complete_in(&self.db, lease, result.as_deref()).await?;
        if let Settled::Done(_) = settled {
            info!(job_id = %lease.job_id, "Job completed by worker");
        }
        Ok(settled)
    }

    /// [`Self::complete_leased`], reduced to its outcome.
    pub async fn complete_by_worker(
        &self,
        job_id: &str,
        worker_id: &str,
        org_id: &str,
        lease_id: Option<&str>,
        allowed_queues: Option<&[String]>,
        result: Option<serde_json::Value>,
    ) -> Result<WorkerOpOutcome> {
        let lease = HeldLease {
            job_id,
            worker_id,
            org_id,
            lease_id,
            queues: allowed_queues,
        };
        Ok(self
            .complete_leased(lease, result.as_ref())
            .await?
            .outcome())
    }

    /// Fail a job for the worker that holds `lease`: rescheduled with a backoff,
    /// or moved to the dead-letter queue (see [`settle::fail`]).
    #[instrument(
        name = "queue.fail_leased",
        skip(self, lease, error),
        fields(job_id = %lease.job_id, worker_id = %lease.worker_id, org_id = %lease.org_id)
    )]
    pub async fn fail_leased(
        &self,
        lease: HeldLease<'_>,
        error: &str,
    ) -> Result<Settled<settle::FailedJob>, sqlx::Error> {
        let settled = settle::fail_in(&self.db, lease, error, true).await?;
        if let Settled::Done(failed) = &settled {
            record_failure(&self.db, lease.job_id, failed, error, None).await;
            warn!(
                job_id = %lease.job_id,
                organization_id = %lease.org_id,
                retry_count = failed.retry_count,
                status = %failed.status,
                "Job failed by worker"
            );
        }
        Ok(settled)
    }

    /// [`Self::fail_leased`], reduced to its outcome.
    pub async fn fail_by_worker(
        &self,
        job_id: &str,
        worker_id: &str,
        org_id: &str,
        lease_id: Option<&str>,
        allowed_queues: Option<&[String]>,
        error: &str,
    ) -> Result<FailByWorkerOutcome> {
        let lease = HeldLease {
            job_id,
            worker_id,
            org_id,
            lease_id,
            queues: allowed_queues,
        };
        let settled = self.fail_leased(lease, error).await?;
        let (will_retry, new_status) = match &settled {
            Settled::Done(failed) => (failed.will_retry(), Some(failed.status.clone())),
            Settled::Repeated(job) => (job.will_retry(), Some(job.status.clone())),
            Settled::Missed(_) => (false, None),
        };
        Ok(FailByWorkerOutcome {
            outcome: settled.outcome(),
            will_retry,
            new_status,
        })
    }

    /// Renew a job's lease.
    ///
    /// Strict policy: expired leases are **not** extended. If the current
    /// `lease_expires_at` is null or already in the past the method returns
    /// [`WorkerOpOutcome::LeaseExpired`] so the caller can respond with
    /// HTTP 409 `LEASE_EXPIRED` / gRPC `FAILED_PRECONDITION` and stop the
    /// worker. This prevents zombie workers from blocking scheduler
    /// reclaim by heart-beating past expiry.
    ///
    /// Requires `organization_id` to prevent cross-tenant lease renewal.
    pub async fn renew_lease(
        &self,
        job_id: &str,
        worker_id: &str,
        organization_id: &str,
        lease_id: Option<&str>,
        allowed_queues: Option<&[String]>,
        lease_duration_secs: i64,
    ) -> Result<WorkerOpOutcome, sqlx::Error> {
        self.renew_lease_for(
            job_id,
            worker_id,
            organization_id,
            lease_id,
            allowed_queues,
            Some(lease_duration_secs),
            lease_duration_secs,
        )
        .await
    }

    /// [`Self::renew_lease`] for a heartbeat that may leave the length out.
    ///
    /// `requested = None` renews for the length the job's lease was granted
    /// with (the claim's `lease_duration_secs`, or the last heartbeat that named
    /// one), and `default_secs` only when that is unknown. Renewing an omitted
    /// length for the 30 s default cut a 600 s claim down to 30 s at its first
    /// heartbeat.
    #[allow(clippy::too_many_arguments)]
    pub async fn renew_lease_for(
        &self,
        job_id: &str,
        worker_id: &str,
        organization_id: &str,
        lease_id: Option<&str>,
        allowed_queues: Option<&[String]>,
        requested: Option<i64>,
        default_secs: i64,
    ) -> Result<WorkerOpOutcome, sqlx::Error> {
        let requested = requested.map(|secs| secs.clamp(1, i32::MAX as i64) as i32);
        let default_secs = default_secs.clamp(1, i32::MAX as i64) as i32;

        let lease = HeldLease {
            job_id,
            worker_id,
            org_id: organization_id,
            lease_id,
            queues: allowed_queues,
        };
        Ok(settle::renew_in(&self.db, lease, requested, default_secs)
            .await?
            .outcome())
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_exponential_backoff() {
        // Test backoff calculation
        for retry in 0..5 {
            let backoff_seconds = 2_i64.pow(retry).min(60);
            println!("Retry {}: {} seconds", retry, backoff_seconds);
        }

        assert_eq!(2_i64.pow(0), 1); // 1 second
        assert_eq!(2_i64.pow(1), 2); // 2 seconds
        assert_eq!(2_i64.pow(2), 4); // 4 seconds
        assert_eq!(2_i64.pow(3), 8); // 8 seconds
        assert_eq!(60_i64.min(2_i64.pow(10)), 60); // Capped at 60 seconds
    }

    #[test]
    fn test_backoff_sequence() {
        // Verify the full backoff sequence
        let expected_seconds = vec![1, 2, 4, 8, 16, 32, 60, 60, 60, 60];

        for (retry, expected) in expected_seconds.iter().enumerate() {
            let backoff_seconds = 2_i64.pow(retry as u32).min(60);
            assert_eq!(
                backoff_seconds, *expected,
                "Retry {} should wait {} seconds",
                retry, expected
            );
        }
    }

    #[test]
    fn test_max_retries_edge_cases() {
        // Test edge cases for retry counting
        let max_retries = 3;
        let cases = vec![(0, true), (2, true), (3, false), (4, false)];

        for (retry_count, expected) in cases {
            assert_eq!(
                retry_count < max_retries,
                expected,
                "retry_count={} max_retries={}",
                retry_count,
                max_retries
            );
        }
    }

    #[test]
    fn test_lease_duration_calculation() {
        use chrono::Duration;

        let now = chrono::Utc::now();
        let lease_duration_secs = 30_i64;
        let lease_expires = now + Duration::seconds(lease_duration_secs);

        assert!(lease_expires > now);
        assert_eq!((lease_expires - now).num_seconds(), 30);
    }

    #[test]
    fn test_priority_ordering() {
        // Higher priority should be processed first
        let priorities = vec![0, 10, -5, 100, 50];
        let mut sorted = priorities.clone();
        sorted.sort_by(|a, b| b.cmp(a)); // DESC order

        assert_eq!(sorted, vec![100, 50, 10, 0, -5]);
    }

    #[test]
    fn test_status_transitions() {
        // Valid status transitions
        let valid_transitions = vec![
            ("pending", "processing"),
            ("pending", "cancelled"),
            ("scheduled", "pending"),
            ("scheduled", "cancelled"),
            ("processing", "completed"),
            ("processing", "failed"),
            ("processing", "pending"), // lease expired
            ("failed", "pending"),     // retry
            ("failed", "deadletter"),
            ("deadletter", "pending"), // manual retry
        ];

        for (from, to) in valid_transitions {
            // Just verify these are recognized states
            assert!(!from.is_empty());
            assert!(!to.is_empty());
        }
    }
}
