//! Settling a leased job: complete, fail, renew and release.
//!
//! REST, the unary gRPC calls and ProcessJobs run these statements, so all of
//! them agree on what a lease is worth. [`complete`], [`fail`] and [`renew`]
//! work on the caller's transaction and leave the commit to it; the `_in`
//! variants bring their own.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};

use super::{
    cancel_steps_of_cancelled_workflows, record_job_history, RequeuedJob, WorkerOpOutcome,
};
use crate::db::repeat_on_conflict;

/// The lease a worker acts under.
#[derive(Debug, Clone, Copy)]
pub struct HeldLease<'a> {
    pub job_id: &'a str,
    pub worker_id: &'a str,
    pub org_id: &'a str,
    /// The fencing token of the claim. `None` never matches a lease.
    pub lease_id: Option<&'a str>,
    /// The queues of the caller's key; `None` is every queue.
    pub queues: Option<&'a [String]>,
}

/// The answer to a worker's operation. Only `Done` changed the job, so only
/// `Done` has events, metrics and history.
#[derive(Debug, Clone)]
pub enum Settled<T> {
    Done(T),
    /// The same call under the same lease was applied before: the worker repeats
    /// it because the first answer was lost, and hears that it succeeded.
    Repeated(Repeat),
    Missed(WorkerOpOutcome),
}

/// The job a repeated call finds.
#[derive(Debug, Clone)]
pub struct Repeat {
    pub status: String,
    /// Seconds until a waiting retry is due.
    pub retry_delay_secs: Option<i64>,
}

impl Repeat {
    /// Whether the failure the call repeats left the job in the queue.
    pub fn will_retry(&self) -> bool {
        self.status == "scheduled" || self.status == "pending"
    }
}

impl<T> Settled<T> {
    pub fn outcome(&self) -> WorkerOpOutcome {
        match self {
            Settled::Done(_) | Settled::Repeated(_) => WorkerOpOutcome::Ok,
            Settled::Missed(outcome) => outcome.clone(),
        }
    }
}

/// What the events of a completed job say about it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CompletedJob {
    pub queue_name: String,
    pub result: Option<serde_json::Value>,
    pub completion_webhook: Option<String>,
    pub completion_webhook_secret: Option<String>,
    /// From the claim to the completion; `None` without a start time.
    pub duration_ms: Option<i64>,
}

/// What the events of a failed job say about it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FailedJob {
    pub queue_name: String,
    pub workflow_id: Option<String>,
    /// `scheduled` for a retry, `cancelled` for a step of a cancelled workflow
    /// that would have had one, else `deadletter`.
    pub status: String,
    pub retry_count: i32,
    /// When the retry is due; only the past start time of a dead-lettered job.
    pub scheduled_at: Option<DateTime<Utc>>,
    pub retry_delay_secs: Option<i64>,
    pub completion_webhook: Option<String>,
    pub completion_webhook_secret: Option<String>,
}

impl FailedJob {
    pub fn will_retry(&self) -> bool {
        self.status == "scheduled"
    }

    pub fn is_dead_lettered(&self) -> bool {
        self.status == "deadletter"
    }
}

/// Complete the job. `result` is JSON text (NULL when the worker sent none).
///
/// The events are made from the returned row. They used to come from a second
/// read after the commit, and when that failed the job's completion webhook was
/// never sent.
pub async fn complete(
    conn: &mut PgConnection,
    lease: HeldLease<'_>,
    result: Option<&str>,
) -> Result<Settled<CompletedJob>, sqlx::Error> {
    let done: Option<CompletedJob> = sqlx::query_as(
        r#"
        UPDATE jobs
        SET
            status = 'completed',
            result = $1::JSONB,
            completed_at = NOW(),
            updated_at = NOW()
        WHERE id = $2
          AND assigned_worker_id = $3
          AND organization_id = $4
          AND status = 'processing'
          AND lease_expires_at IS NOT NULL
          AND lease_expires_at > NOW()
          AND lease_id = $5
          AND queue_in_key_scope(queue_name, $6::TEXT[])
        RETURNING
            queue_name,
            result,
            completion_webhook,
            completion_webhook_secret,
            (EXTRACT(EPOCH FROM (completed_at - started_at)) * 1000)::BIGINT AS duration_ms
        "#,
    )
    .bind(result)
    .bind(lease.job_id)
    .bind(lease.worker_id)
    .bind(lease.org_id)
    .bind(lease.lease_id)
    .bind(lease.queues)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(done) = done else {
        return classify_miss(conn, lease, Operation::Complete).await;
    };

    // Children linked by `parent_job_id` (the trigger releases those linked by
    // `job_dependencies`). Do not force TRUE: a child may have other
    // dependencies that are still open.
    let unblocked = sqlx::query(
        r#"
        UPDATE jobs
        SET
            dependencies_met = recomputed.met,
            updated_at = NOW()
        FROM (
            SELECT id, check_job_dependencies_met(id) AS met
            FROM jobs
            WHERE parent_job_id = $1
              AND organization_id = $2
              AND status IN ('pending', 'scheduled')
        ) recomputed
        WHERE jobs.id = recomputed.id
          AND jobs.parent_job_id = $1
          AND jobs.organization_id = $2
          AND jobs.status IN ('pending', 'scheduled')
          AND jobs.dependencies_met IS DISTINCT FROM recomputed.met
        "#,
    )
    .bind(lease.job_id)
    .bind(lease.org_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if unblocked > 0 {
        tracing::info!(
            parent_job_id = %lease.job_id,
            unblocked_children = unblocked,
            "Unblocked child jobs after parent completion"
        );
    }
    Ok(Settled::Done(done))
}

/// Fail the job: a retry after a backoff (1, 2, 4 ... 60 s and up to half a
/// second) while retries are left and `may_retry`, else the dead-letter queue
/// with its audit row, in one statement. A step of a cancelled workflow is
/// cancelled instead of tried again.
pub async fn fail(
    conn: &mut PgConnection,
    lease: HeldLease<'_>,
    error: &str,
    may_retry: bool,
) -> Result<Settled<FailedJob>, sqlx::Error> {
    let failed: Option<FailedJob> = sqlx::query_as(
        r#"
        WITH failed AS (
            UPDATE jobs
            SET
                status = CASE
                    WHEN $1 AND retry_count < max_retries THEN 'scheduled'
                    ELSE 'deadletter'
                END,
                last_error = $2,
                -- Dead-lettering counts no further retry: the audit row's
                -- total_retries is the retries that were run.
                retry_count = CASE
                    WHEN $1 AND retry_count < max_retries THEN retry_count + 1
                    ELSE retry_count
                END,
                scheduled_at = CASE
                    WHEN $1 AND retry_count < max_retries
                    THEN NOW() + make_interval(
                        secs => LEAST(POWER(2, LEAST(retry_count, 6)), 60) + random() * 0.5
                    )
                    ELSE scheduled_at
                END,
                assigned_worker_id = NULL,
                -- lease_id stays, as on a completed job: it is how a repeat of
                -- this call is recognised. The next claim replaces it.
                lease_expires_at = NULL,
                updated_at = NOW()
            WHERE id = $3
              AND assigned_worker_id = $4
              AND organization_id = $5
              AND status = 'processing'
              AND lease_expires_at IS NOT NULL
              AND lease_expires_at > NOW()
              AND lease_id = $6
              AND queue_in_key_scope(queue_name, $7::TEXT[])
            RETURNING id, organization_id, queue_name, workflow_id, status, payload, retry_count,
                      scheduled_at, completion_webhook, completion_webhook_secret
        ),
        audit AS (
            INSERT INTO dead_letter_queue (
                id, job_id, organization_id, queue_name, reason,
                original_payload, error_details, created_at
            )
            SELECT
                gen_random_uuid()::TEXT,
                id,
                organization_id,
                queue_name,
                $2,
                payload,
                jsonb_build_object('final_error', $2::TEXT, 'total_retries', retry_count),
                NOW()
            FROM failed
            WHERE status = 'deadletter'
        )
        SELECT
            queue_name,
            workflow_id,
            status,
            retry_count,
            scheduled_at,
            CASE
                WHEN status = 'scheduled'
                THEN EXTRACT(EPOCH FROM (scheduled_at - NOW()))::BIGINT
            END AS retry_delay_secs,
            completion_webhook,
            completion_webhook_secret
        FROM failed
        "#,
    )
    .bind(may_retry)
    .bind(error)
    .bind(lease.job_id)
    .bind(lease.worker_id)
    .bind(lease.org_id)
    .bind(lease.lease_id)
    .bind(lease.queues)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(mut failed) = failed else {
        return classify_miss(conn, lease, Operation::Fail).await;
    };
    if failed.will_retry() && failed.workflow_id.is_some() {
        let step = [lease.job_id.to_string()];
        if !cancel_steps_of_cancelled_workflows(conn, &step)
            .await?
            .is_empty()
        {
            failed.status = "cancelled".to_string();
            failed.scheduled_at = None;
            failed.retry_delay_secs = None;
        }
    }
    Ok(Settled::Done(failed))
}

/// Renew the lease for `requested` seconds and return its new end. Without a
/// length it keeps the one it was granted with (the claim's, or the last
/// renewal's that named one); `default_secs` counts only for a job that has
/// none recorded.
///
/// An expired lease is never extended: the recovery sweep owns it.
pub async fn renew(
    conn: &mut PgConnection,
    lease: HeldLease<'_>,
    requested: Option<i32>,
    default_secs: i32,
) -> Result<Settled<DateTime<Utc>>, sqlx::Error> {
    let expires_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        r#"
        UPDATE jobs
        SET lease_expires_at = NOW() + make_interval(
                secs => COALESCE($1::INT, lease_duration_secs, $7::INT)
            ),
            lease_duration_secs = COALESCE($1::INT, lease_duration_secs),
            updated_at = NOW()
        WHERE id = $2
          AND assigned_worker_id = $3
          AND organization_id = $4
          AND status = 'processing'
          AND lease_expires_at IS NOT NULL
          AND lease_expires_at > NOW()
          AND lease_id = $5
          AND queue_in_key_scope(queue_name, $6::TEXT[])
        RETURNING lease_expires_at
        "#,
    )
    .bind(requested)
    .bind(lease.job_id)
    .bind(lease.worker_id)
    .bind(lease.org_id)
    .bind(lease.lease_id)
    .bind(lease.queues)
    .bind(default_secs)
    .fetch_optional(&mut *conn)
    .await?;
    match expires_at {
        Some(expires_at) => Ok(Settled::Done(expires_at)),
        None => classify_miss(conn, lease, Operation::Renew).await,
    }
}

/// Give the job back unfinished: it waits again at once, in its old place in the
/// queue, and no retry is counted. A step of a cancelled workflow is cancelled.
///
/// The lease goes with it, so a repeat of the call finds it lost.
pub async fn release(
    conn: &mut PgConnection,
    lease: HeldLease<'_>,
) -> Result<Settled<RequeuedJob>, sqlx::Error> {
    let released: Option<RequeuedJob> = sqlx::query_as(
        r#"
        UPDATE jobs
        SET
            status = 'pending',
            assigned_worker_id = NULL,
            lease_id = NULL,
            lease_expires_at = NULL,
            updated_at = NOW()
        WHERE id = $1
          AND assigned_worker_id = $2
          AND organization_id = $3
          AND status = 'processing'
          AND lease_expires_at IS NOT NULL
          AND lease_expires_at > NOW()
          AND lease_id = $4
          AND queue_in_key_scope(queue_name, $5::TEXT[])
        RETURNING id, organization_id, queue_name, workflow_id, status
        "#,
    )
    .bind(lease.job_id)
    .bind(lease.worker_id)
    .bind(lease.org_id)
    .bind(lease.lease_id)
    .bind(lease.queues)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(mut released) = released else {
        return classify_miss(conn, lease, Operation::Release).await;
    };
    let job = [released.id.clone()];
    if released.workflow_id.is_some()
        && !cancel_steps_of_cancelled_workflows(conn, &job)
            .await?
            .is_empty()
    {
        released.status = "cancelled".to_string();
    }
    Ok(Settled::Done(released))
}

/// [`release`] in a transaction of its own, with its history row.
pub async fn release_in(
    pool: &PgPool,
    lease: HeldLease<'_>,
) -> Result<Settled<RequeuedJob>, sqlx::Error> {
    let settled = repeat_on_conflict("release", || async {
        let mut tx = pool.begin().await?;
        let settled = release(&mut tx, lease).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(settled)
    })
    .await?;
    if let Settled::Done(job) = &settled {
        let event = if job.status == "cancelled" {
            "cancelled"
        } else {
            "released"
        };
        let details = serde_json::json!({ "worker_id": lease.worker_id });
        record_job_history(pool, lease.job_id, event, details).await;
    }
    Ok(settled)
}

/// [`complete`] in a transaction of its own, with its history row.
pub async fn complete_in(
    pool: &PgPool,
    lease: HeldLease<'_>,
    result: Option<&str>,
) -> Result<Settled<CompletedJob>, sqlx::Error> {
    let settled = repeat_on_conflict("complete", || async {
        let mut tx = pool.begin().await?;
        let settled = complete(&mut tx, lease, result).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(settled)
    })
    .await?;
    if let Settled::Done(_) = settled {
        record_job_history(pool, lease.job_id, "completed", serde_json::json!({})).await;
    }
    Ok(settled)
}

/// [`fail`] in a transaction of its own. The history row is the caller's
/// ([`super::record_failure`]): it names the protocol.
pub async fn fail_in(
    pool: &PgPool,
    lease: HeldLease<'_>,
    error: &str,
    may_retry: bool,
) -> Result<Settled<FailedJob>, sqlx::Error> {
    repeat_on_conflict("fail", || async {
        let mut tx = pool.begin().await?;
        let settled = fail(&mut tx, lease, error, may_retry).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(settled)
    })
    .await
}

/// [`renew`], then a sign of life for the worker.
pub async fn renew_in(
    pool: &PgPool,
    lease: HeldLease<'_>,
    requested: Option<i32>,
    default_secs: i32,
) -> Result<Settled<DateTime<Utc>>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let settled = renew(&mut conn, lease, requested, default_secs).await?;
    drop(conn);
    if let Settled::Done(_) = settled {
        note_worker_alive(pool, lease.org_id, lease.worker_id).await;
    }
    Ok(settled)
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Complete,
    Fail,
    Renew,
    Release,
}

/// Why no row matched the lease.
///
/// The lease is compared before the status, and the job is looked up without
/// the worker: every path that takes a job from a worker (the lease sweep,
/// another claim) clears or replaces both. Asking for the worker found nothing
/// and told one that had lost its job "not found", on which no client stops the
/// handler.
///
/// Only a claim sets `lease_id` and only losing the lease clears it, so a job
/// that is no longer `processing` but still has this one was settled under it.
async fn classify_miss<T>(
    conn: &mut PgConnection,
    lease: HeldLease<'_>,
    operation: Operation,
) -> Result<Settled<T>, sqlx::Error> {
    type Row = (String, Option<String>, Option<String>, bool, Option<i64>);
    let row: Option<Row> = sqlx::query_as(
        r#"
        SELECT status, lease_id, assigned_worker_id,
               COALESCE(lease_expires_at > NOW(), FALSE),
               CASE
                   WHEN status = 'scheduled'
                   THEN GREATEST(EXTRACT(EPOCH FROM (scheduled_at - NOW())), 0)::BIGINT
               END
        FROM jobs
        WHERE id = $1
          AND organization_id = $2
          AND queue_in_key_scope(queue_name, $3::TEXT[])
        "#,
    )
    .bind(lease.job_id)
    .bind(lease.org_id)
    .bind(lease.queues)
    .fetch_optional(&mut *conn)
    .await?;

    let Some((status, current_lease, current_worker, live, retry_delay_secs)) = row else {
        return Ok(Settled::Missed(WorkerOpOutcome::NotOwned));
    };
    let processing = status == "processing";
    if lease.lease_id.is_some() && lease.lease_id != current_lease.as_deref() {
        return Ok(Settled::Missed(if processing && live {
            WorkerOpOutcome::LeaseMismatch
        } else {
            WorkerOpOutcome::LeaseExpired
        }));
    }
    let other_worker = current_worker.as_deref() != Some(lease.worker_id);
    let outcome = if other_worker && (current_worker.is_some() || lease.lease_id.is_none()) {
        // The right lease with somebody else's worker id, or no lease at all.
        WorkerOpOutcome::NotOwned
    } else if !processing {
        let repeated = match operation {
            Operation::Complete => status == "completed",
            // The retry may have been activated, cancelled or retried since.
            Operation::Fail => status != "completed",
            Operation::Renew | Operation::Release => false,
        };
        if repeated {
            return Ok(Settled::Repeated(Repeat {
                status,
                retry_delay_secs,
            }));
        }
        WorkerOpOutcome::AlreadyFinished(status)
    } else if !live {
        WorkerOpOutcome::LeaseExpired
    } else if lease.lease_id.is_none() {
        WorkerOpOutcome::LeaseMismatch
    } else {
        // The row changed between the two statements; the caller may ask again.
        WorkerOpOutcome::NotOwned
    };
    Ok(Settled::Missed(outcome))
}

/// A renewal proves that the worker is alive too. Without this a worker busy in
/// one long job (and sending no worker heartbeats) was marked offline by the
/// stale-worker sweep. Best effort: the renewal is what matters.
pub async fn note_worker_alive(pool: &PgPool, org_id: &str, worker_id: &str) {
    if let Err(e) = sqlx::query(
        "UPDATE workers SET last_heartbeat = NOW() \
         WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1 \
           AND status IN ('healthy', 'degraded')",
    )
    .bind(worker_id)
    .bind(org_id)
    .execute(pool)
    .await
    {
        tracing::debug!(error = %e, worker_id, "Could not refresh worker heartbeat");
    }
}
