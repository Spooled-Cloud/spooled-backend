//! Background scheduler for Spooled Backend
//!
//! This module handles background tasks:
//! - Scheduled job activation
//! - Cron schedule processing
//! - Expired lease recovery
//! - Metrics collection
//! - Dead job cleanup

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use sqlx::PgPool;
use tokio::sync::watch;
use tokio::time::interval;
use tracing::{debug, error, info, warn};

use crate::api::handlers::health::RuntimeHealth;
use crate::api::middleware::limits::{
    check_job_limits_generic, check_new_queue_limit_generic_conn, check_payload_size_generic,
    daily_jobs_limit, lock_resource, queue_name_exists, refund_daily_jobs,
    try_increment_daily_jobs, LimitCheckError,
};
use crate::cache::RedisCache;
use crate::models::{CronSchedule, DEPENDENCY_FAILED_CANCEL_REASON, PARENT_FAILED_CANCEL_REASON};
use crate::observability::Metrics;
use crate::outgoing_webhooks::service::OutgoingWebhookService;

/// Jobs one retention statement deletes per pass (completed/cancelled, and
/// failed/dead-lettered, each). Every deleted job also runs its foreign-key
/// actions and the dependents trigger, about 0.06-0.09 ms a job with every
/// referencing column indexed (measured at 130k jobs / 450k schedule_runs), so
/// a full batch holds the scheduler loop for well under half a second. A
/// backlog (a plan downgrade, a lowered retention override) is worked off over
/// several passes, 1.4M jobs a day per statement.
const RETENTION_JOB_BATCH: i64 = 5_000;

/// The schedule_runs retention sweep: up to 10,000 runs older than their
/// organization's `history_retention_days`.
///
/// The cutoff is per organization, so it cannot bound one scan of the
/// `started_at` index, and the previous `id IN (SELECT ... JOIN ...)` form read
/// all of schedule_runs twice per pass. The old runs are picked per schedule,
/// a range scan of `idx_schedule_runs_schedule_started` (migration
/// 20261013140100) each, and deleted by primary key. 450k runs: first pass
/// 84 ms -> 50 ms; a pass with nothing to delete 26 ms -> 0.7 ms.
pub const SCHEDULE_RUNS_RETENTION_SQL: &str = r#"
    DELETE FROM schedule_runs
    WHERE id = ANY(ARRAY(
        SELECT old.id
        FROM schedules s
        JOIN organizations o ON s.organization_id = o.id
        CROSS JOIN LATERAL (
            SELECT sr.id
            FROM schedule_runs sr
            WHERE sr.schedule_id = s.id
              AND sr.started_at < NOW() - (
                COALESCE(
                    custom_retention_days(o.custom_limits, 'history_retention_days'),
                    CASE o.plan_tier
                        WHEN 'enterprise' THEN 90
                        WHEN 'pro' THEN 30
                        WHEN 'starter' THEN 7
                        ELSE 1  -- free tier default
                    END
                ) || ' days'
              )::INTERVAL
            LIMIT 10000
        ) old
        LIMIT 10000
    ))
"#;

/// The next fire strictly after `at`.
///
/// Computed again at commit from the database clock. A slot taken from the
/// clock at the start of the batch can already be due by the time the row is
/// updated (a seconds-level cron, a slow insert), and storing it makes the
/// next pass enqueue the same occurrence again.
fn next_run_after_clock(
    cron: Option<&CronSchedule>,
    timezone: &str,
    at: chrono::DateTime<Utc>,
) -> Option<chrono::DateTime<Utc>> {
    let cron = cron?;
    let mut cursor = at;
    for _ in 0..128 {
        let candidate = cron.next_run_after_in_timezone(cursor, timezone)?;
        if candidate > at {
            return Some(candidate);
        }
        // `next_run_after` is exclusive, so this is a tie. Step so the loop
        // cannot sit on one instant.
        cursor = candidate + chrono::Duration::milliseconds(1);
    }
    None
}

/// The next fire strictly after `at`, counted from the occurrence that fired.
///
/// A fixed-time schedule inside a repeated fall-back hour shows why the
/// occurrence matters: `59 1 * * *` in New York fires 01:59 EDT on the
/// fall-back day. A tick that commits late, at 01:01 EST, and counts from
/// that clock gets the repeated 01:59 (EST) an hour later, so the schedule
/// fired twice that day (CORE-5). Counting from the fired occurrence skips the
/// repeat, as an on-time tick does. Steps forward from it until past `at`;
/// after long downtime (more than 128 missed fires) or without a stored
/// occurrence it falls back to the clock.
pub fn next_run_after_occurrence(
    cron: Option<&CronSchedule>,
    timezone: &str,
    fired: Option<chrono::DateTime<Utc>>,
    at: chrono::DateTime<Utc>,
) -> Option<chrono::DateTime<Utc>> {
    let schedule = cron?;
    if let Some(fired) = fired {
        let mut cursor = fired;
        for _ in 0..128 {
            let Some(candidate) = schedule.next_run_after_in_timezone(cursor, timezone) else {
                break;
            };
            if candidate > at {
                return Some(candidate);
            }
            cursor = candidate.max(cursor + chrono::Duration::milliseconds(1));
        }
    }
    next_run_after_clock(cron, timezone, at)
}

/// Background scheduler that runs periodic maintenance tasks
pub struct Scheduler {
    db: Arc<PgPool>,
    cache: Option<Arc<RedisCache>>,
    metrics: Arc<Metrics>,
    outgoing_webhooks: Arc<OutgoingWebhookService>,
    /// Where each loop pass is reported for `/health`.
    runtime: Option<Arc<RuntimeHealth>>,
}

/// Marks the scheduler stopped when dropped, so `/health` sees it however
/// `run` ends, a panic included.
struct MarkStoppedOnDrop(Arc<RuntimeHealth>);

impl Drop for MarkStoppedOnDrop {
    fn drop(&mut self) {
        self.0.scheduler_stopped();
    }
}

/// A job a scheduler sweep has just moved to `deadletter`.
#[derive(sqlx::FromRow)]
struct DeadletteredJob {
    id: String,
    /// Its status before; `None` is `processing`.
    #[sqlx(default)]
    old_status: Option<String>,
    organization_id: String,
    queue_name: String,
    retry_count: i32,
    completion_webhook: Option<String>,
    completion_webhook_secret: Option<String>,
}

/// The `cancelled` history rows of jobs a sweep has just cancelled.
async fn record_cancelled<T>(
    conn: &mut sqlx::PgConnection,
    jobs: &[T],
    id: impl Fn(&T) -> &String,
    reason: &str,
) -> Result<(), sqlx::Error> {
    let ids: Vec<String> = jobs.iter().map(|job| id(job).clone()).collect();
    crate::queue::record_job_events(
        conn,
        &ids,
        "cancelled",
        serde_json::json!({ "reason": reason }),
    )
    .await
}

/// `Some(message)` when this cron insert would open a queue the plan does not
/// allow. Holds the same queues lock as `POST /jobs` until `tx` commits, and
/// re-checks after the lock. An active schedule already counts as its queue,
/// so the usual fire takes no lock.
async fn cron_new_queue_refusal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: &str,
    queue_name: &str,
) -> Result<Option<String>> {
    if queue_name_exists(&mut *tx, org_id, queue_name).await? {
        return Ok(None);
    }
    lock_resource(&mut *tx, org_id, "queues").await?;
    if queue_name_exists(&mut *tx, org_id, queue_name).await? {
        return Ok(None);
    }
    match check_new_queue_limit_generic_conn(&mut *tx, org_id, 1).await {
        Ok(()) => Ok(None),
        Err(LimitCheckError::LimitExceeded(err)) => Ok(Some(err.to_string())),
        Err(other) => Err(anyhow::anyhow!(other.to_string())),
    }
}

/// A waiting job (`child`) whose `parent_job_id` can no longer complete.
const PARENT_CANNOT_COMPLETE: &str = r#"
    child.parent_job_id IS NOT NULL
    AND child.status IN ('pending', 'scheduled')
    AND (child.dependencies_met = FALSE OR child.dependencies_met IS NULL)
    AND EXISTS (
        SELECT 1 FROM jobs parent
        WHERE parent.id = child.parent_job_id
          AND parent.organization_id = child.organization_id
          AND parent.status IN ('failed', 'deadletter', 'cancelled')
    )
    -- dependency_mode any: another job_dependencies alternative that
    -- can still complete means this parent failing is not fatal.
    AND (
        COALESCE(child.dependency_mode, 'all') <> 'any'
        OR NOT EXISTS (
            SELECT 1
            FROM job_dependencies jd
            JOIN jobs dep ON dep.id = jd.depends_on_job_id
            WHERE jd.job_id = child.id
              AND dep.organization_id = child.organization_id
              AND dep.id IS DISTINCT FROM child.parent_job_id
              AND dep.status NOT IN ('failed', 'deadletter', 'cancelled')
        )
    )
"#;

/// A waiting job (`child`) whose `job_dependencies` can no longer be met.
const DEPENDENCIES_CANNOT_COMPLETE: &str = r#"
    child.status IN ('pending', 'scheduled')
    AND (child.dependencies_met = FALSE OR child.dependencies_met IS NULL)
    AND EXISTS (
        SELECT 1 FROM job_dependencies jd WHERE jd.job_id = child.id
    )
    AND (
        (
            COALESCE(child.dependency_mode, 'all') != 'any'
            AND EXISTS (
                SELECT 1
                FROM job_dependencies jd
                JOIN jobs dep ON dep.id = jd.depends_on_job_id
                WHERE jd.job_id = child.id
                  AND dep.organization_id = child.organization_id
                  AND dep.status IN ('failed', 'deadletter', 'cancelled')
            )
        )
        OR
        (
            COALESCE(child.dependency_mode, 'all') = 'any'
            AND NOT EXISTS (
                SELECT 1
                FROM job_dependencies jd
                JOIN jobs dep ON dep.id = jd.depends_on_job_id
                WHERE jd.job_id = child.id
                  AND dep.organization_id = child.organization_id
                  AND dep.status NOT IN ('failed', 'deadletter', 'cancelled')
            )
        )
    )
"#;

impl Scheduler {
    /// Create a new scheduler
    pub fn new(
        db: Arc<PgPool>,
        cache: Option<Arc<RedisCache>>,
        metrics: Arc<Metrics>,
        outgoing_webhooks: Arc<OutgoingWebhookService>,
    ) -> Self {
        Self {
            db,
            cache,
            metrics,
            outgoing_webhooks,
            runtime: None,
        }
    }

    /// Report every loop pass to `runtime`, which `/health` reads.
    pub fn with_runtime_health(mut self, runtime: Arc<RuntimeHealth>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Run all background tasks
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        info!("Background scheduler starting");
        let _stopped = self.runtime.clone().map(MarkStoppedOnDrop);

        // Task intervals
        let mut scheduled_job_ticker = interval(Duration::from_secs(5));
        // Process cron schedules.
        let mut cron_ticker = interval(Duration::from_secs(10));
        // The API layer now rejects worker ops on expired leases (409 LEASE_EXPIRED),
        // so this ticker is a secondary safety net that reclaims rows abandoned by
        // crashed workers. Dropped from 30s → 10s so a second worker can reclaim
        // within ~15s of lease expiry.
        let mut lease_recovery_ticker = interval(Duration::from_secs(10));
        let mut metrics_ticker = interval(Duration::from_secs(15));
        let mut cleanup_ticker = interval(Duration::from_secs(300)); // 5 minutes
        let mut dependency_ticker = interval(Duration::from_secs(10)); // Check job dependencies

        loop {
            // The loop passes at least every 5 s; a pass that hangs stops
            // these heartbeats and `/health` reports the scheduler down.
            if let Some(runtime) = &self.runtime {
                runtime.scheduler_tick();
            }
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("Scheduler shutdown signal received");
                        break;
                    }
                }

                _ = scheduled_job_ticker.tick() => {
                    if let Err(e) = self.activate_scheduled_jobs().await {
                        error!(error = %e, "Failed to activate scheduled jobs");
                    }
                }

                _ = cron_ticker.tick() => {
                    if let Err(e) = self.process_cron_schedules().await {
                        error!(error = %e, "Failed to process cron schedules");
                    }
                }

                _ = lease_recovery_ticker.tick() => {
                    if let Err(e) = self.recover_expired_leases().await {
                        error!(error = %e, "Failed to recover expired leases");
                    }
                }

                _ = metrics_ticker.tick() => {
                    if let Err(e) = self.update_metrics().await {
                        error!(error = %e, "Failed to update metrics");
                    }
                }

                _ = cleanup_ticker.tick() => {
                    if let Err(e) = self.cleanup_stale_workers().await {
                        error!(error = %e, "Failed to cleanup stale workers");
                    }
                }

                // Periodically check and update job dependencies
                _ = dependency_ticker.tick() => {
                    if let Err(e) = self.update_job_dependencies().await {
                        error!(error = %e, "Failed to update job dependencies");
                    }
                }
            }
        }

        info!("Scheduler shutdown complete");
        Ok(())
    }

    /// Activate jobs that are scheduled to run now
    async fn activate_scheduled_jobs(&self) -> Result<()> {
        let result = sqlx::query(
            r#"
            UPDATE jobs
            SET 
                status = 'pending',
                updated_at = NOW()
            WHERE 
                status = 'scheduled'
                AND scheduled_at <= NOW()
            "#,
        )
        .execute(&*self.db)
        .await?;

        let activated = result.rows_affected();
        if activated > 0 {
            info!(count = activated, "Activated scheduled jobs");

            // Update metrics when jobs are activated
            self.metrics.jobs_pending.add(activated as i64);

            // Publish notifications for activated jobs WITH org context
            if let Some(ref cache) = self.cache {
                // Get the queue names AND org_ids for activated jobs
                let queues: Vec<(String, String)> = sqlx::query_as(
                    r#"
                    SELECT DISTINCT organization_id, queue_name 
                    FROM jobs 
                    WHERE status = 'pending' 
                    AND scheduled_at IS NOT NULL
                    AND scheduled_at <= NOW() + INTERVAL '5 seconds'
                    "#,
                )
                .fetch_all(&*self.db)
                .await?;

                for (org_id, queue_name) in queues {
                    // Include org_id in channel name
                    let _ = cache
                        .publish(
                            &format!("org:{}:queue:{}", org_id, queue_name),
                            "scheduled_activated",
                        )
                        .await;
                }
            }
        }

        Ok(())
    }

    /// Recover jobs with expired leases (worker crashed or timed out)
    pub async fn recover_expired_leases(&self) -> Result<()> {
        // Only retry jobs that haven't exceeded max_retries
        // Jobs that have exceeded max_retries should go to deadletter

        // First, recover jobs that can still be retried. The history row is in
        // the same statement as the deadletter half below: a timeout used to
        // change retry_count and last_error with nothing on GET /jobs/{id}/history.
        let recovered: i64 = sqlx::query_scalar(
            r#"
            WITH recovered AS (
                UPDATE jobs
                SET
                    status = 'pending',
                    assigned_worker_id = NULL,
                    lease_id = NULL,
                    lease_expires_at = NULL,
                    retry_count = retry_count + 1,
                    last_error = 'Lease expired (worker timeout)',
                    updated_at = NOW()
                WHERE
                    status = 'processing'
                    -- `<=` so the expiry boundary is owned by reclaim: worker operations
                    -- require `lease_expires_at > NOW()`, so at exactly NOW() the lease is
                    -- no longer worker-usable and must be reclaimable (with `<` a lease at
                    -- the exact tick was neither usable nor reclaimable).
                    AND lease_expires_at <= NOW()
                    AND retry_count < max_retries
                RETURNING id, organization_id, retry_count
            ),
            history AS (
                INSERT INTO job_history (id, job_id, event_type, details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    id,
                    'retry_scheduled',
                    jsonb_build_object(
                        'error', 'Lease expired (worker timeout)',
                        'retry_count', retry_count,
                        'organization_id', organization_id
                    ),
                    NOW()
                FROM recovered
            )
            SELECT COUNT(*) FROM recovered
            "#,
        )
        .fetch_one(&*self.db)
        .await?;

        let recovered = recovered as u64;
        if recovered > 0 {
            warn!(count = recovered, "Recovered expired leases");
            self.metrics.jobs_retried.inc_by(recovered);
        }

        // Move jobs that have exceeded max_retries to deadletter. Also insert a
        // dead_letter_queue row, matching the explicit-fail path in queue/mod.rs —
        // otherwise jobs that die via worker timeout are missing from the DLQ
        // audit table — and the `deadlettered` job_history row that path writes.
        // The moved rows come back so the failure is announced like a reported one.
        let deadlettered: Vec<DeadletteredJob> = sqlx::query_as(
            r#"
            WITH deadlettered AS (
                UPDATE jobs
                SET
                    status = 'deadletter',
                    assigned_worker_id = NULL,
                    lease_id = NULL,
                    lease_expires_at = NULL,
                    last_error = 'Max retries exceeded after lease expiration',
                    updated_at = NOW()
                WHERE
                    status = 'processing'
                    -- Match reclaim path: `<=` so the expiry boundary is owned by
                    -- recovery. Worker ops require `lease_expires_at > NOW()`, so at
                    -- exactly NOW() an exhausted lease is neither usable nor (with
                    -- `<`) deadletterable — a one-tick stuck window.
                    AND lease_expires_at <= NOW()
                    AND retry_count >= max_retries
                RETURNING id, organization_id, queue_name, payload, retry_count,
                          completion_webhook, completion_webhook_secret
            ),
            dlq AS (
                INSERT INTO dead_letter_queue
                    (id, job_id, organization_id, queue_name, reason, original_payload, error_details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    id,
                    organization_id,
                    queue_name,
                    'Max retries exceeded after lease expiration',
                    payload,
                    jsonb_build_object(
                        'final_error', 'Max retries exceeded after lease expiration',
                        'total_retries', retry_count
                    ),
                    NOW()
                FROM deadlettered
            ),
            history AS (
                INSERT INTO job_history (id, job_id, event_type, details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    id,
                    'deadlettered',
                    jsonb_build_object(
                        'error', 'Max retries exceeded after lease expiration',
                        'total_retries', retry_count,
                        'organization_id', organization_id
                    ),
                    NOW()
                FROM deadlettered
            )
            SELECT id, organization_id, queue_name, retry_count,
                   completion_webhook, completion_webhook_secret
            FROM deadlettered
            "#,
        )
        .fetch_all(&*self.db)
        .await?;

        if !deadlettered.is_empty() {
            warn!(
                count = deadlettered.len(),
                "Moved expired jobs to deadletter queue"
            );
            self.metrics
                .jobs_deadlettered
                .inc_by(deadlettered.len() as u64);
            self.announce_deadlettered(
                &deadlettered,
                "Max retries exceeded after lease expiration",
            )
            .await;
        }

        Ok(())
    }

    /// Announce jobs a sweep moved to `deadletter` the way the REST/gRPC fail path
    /// announces a reported failure: realtime `JobStatusChange` + `JobFailed`, the
    /// `job.failed` outgoing webhook and the job's completion webhook. Without
    /// this, the most common production failure (a worker dying on the last
    /// attempt) was the only silent one.
    async fn announce_deadlettered(&self, jobs: &[DeadletteredJob], error: &str) {
        // Realtime is best effort. Each publish to a hung Redis waits out its
        // command timeout, and this runs on the one scheduler loop, so the first
        // failure ends realtime for the rest of the batch.
        let mut realtime = self.cache.as_deref();
        for job in jobs {
            if let Some(cache) = realtime {
                let now = Utc::now().to_rfc3339();
                let channel = format!("org:{}:events", job.organization_id);
                for event in [
                    serde_json::json!({
                        "type": "JobStatusChange",
                        "data": {
                            "job_id": job.id,
                            "queue_name": job.queue_name,
                            "old_status": job.old_status.as_deref().unwrap_or("processing"),
                            "new_status": "deadletter",
                            "timestamp": now,
                        }
                    }),
                    serde_json::json!({
                        "type": "JobFailed",
                        "data": {
                            "job_id": job.id,
                            "queue_name": job.queue_name,
                            "error": error,
                            "retry_count": job.retry_count,
                            "timestamp": now,
                        }
                    }),
                ] {
                    if let Err(e) = cache.publish(&channel, &event.to_string()).await {
                        warn!(error = %e, "Realtime publish failed; skipping it for the rest of this sweep");
                        realtime = None;
                        break;
                    }
                }
            }

            let event = serde_json::json!({
                "job_id": job.id,
                "queue_name": job.queue_name,
                "status": "deadletter",
                "error": error,
            });
            self.outgoing_webhooks.spawn_dispatch(
                job.organization_id.clone(),
                "job.failed".to_string(),
                job.id.clone(),
                event.clone(),
            );
            if let Some(url) = job.completion_webhook.clone().filter(|u| !u.is_empty()) {
                crate::outgoing_webhooks::service::spawn_completion_webhook(
                    &job.organization_id,
                    url,
                    "job.failed".to_string(),
                    event,
                    job.completion_webhook_secret
                        .clone()
                        .filter(|s| !s.is_empty()),
                );
            }
        }
    }

    /// Update Prometheus metrics from database
    async fn update_metrics(&self) -> Result<()> {
        // Job status counts
        let counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
            r#"
            SELECT 
                COUNT(*) FILTER (WHERE status = 'pending') as pending,
                COUNT(*) FILTER (WHERE status = 'processing') as processing,
                COUNT(*) FILTER (WHERE status = 'completed') as completed,
                COUNT(*) FILTER (WHERE status = 'failed') as failed,
                COUNT(*) FILTER (WHERE status = 'deadletter') as deadletter
            FROM jobs
            "#,
        )
        .fetch_one(&*self.db)
        .await?;

        self.metrics.jobs_pending.set(counts.0);
        self.metrics.jobs_processing.set(counts.1);

        // Worker counts
        let worker_counts: (i64, i64) = sqlx::query_as(
            r#"
            SELECT 
                COUNT(*) as total,
                COUNT(*) FILTER (WHERE status = 'healthy') as healthy
            FROM workers
            WHERE last_heartbeat > NOW() - INTERVAL '2 minutes'
            "#,
        )
        .fetch_one(&*self.db)
        .await?;

        self.metrics.workers_active.set(worker_counts.0);
        self.metrics.workers_healthy.set(worker_counts.1);

        // Max job age (CRITICAL metric for queue health)
        let max_age: Option<(Option<i64>,)> = sqlx::query_as(
            r#"
            SELECT EXTRACT(EPOCH FROM (NOW() - MIN(created_at)))::BIGINT
            FROM jobs
            WHERE status IN ('pending', 'scheduled')
            "#,
        )
        .fetch_optional(&*self.db)
        .await?;

        if let Some((Some(age),)) = max_age {
            self.metrics.job_max_age_seconds.set(age);
        }

        debug!("Metrics updated");
        Ok(())
    }

    /// Process cron schedules and create jobs
    ///
    /// Uses transaction to prevent duplicate jobs if schedule update fails
    /// Each schedule is processed in its own transaction to ensure locks are effective
    pub async fn process_cron_schedules(&self) -> Result<()> {
        #[derive(sqlx::FromRow)]
        struct ScheduleRecord {
            id: String,
            organization_id: String,
            cron_expression: String,
            timezone: String,
            queue_name: String,
            payload_template: serde_json::Value,
            priority: i32,
            max_retries: i32,
            timeout_seconds: i32,
            tags: Option<serde_json::Value>,
            next_run_at: Option<chrono::DateTime<Utc>>,
        }

        // First, get IDs of schedules that are due (without lock, just to know what to process).
        // A soft-deleted org (plan_tier 'deleted') has no usable keys, so nothing could
        // ever claim what its schedules enqueue; it is skipped like every other entry
        // point skips it, even for schedules left active from before soft delete
        // started pausing them.
        let schedule_ids: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT s.id
            FROM schedules s
            JOIN organizations o ON o.id = s.organization_id
            WHERE s.is_active = TRUE
              AND s.next_run_at IS NOT NULL
              AND s.next_run_at <= NOW()
              AND o.plan_tier <> 'deleted'
            LIMIT 100
            "#,
        )
        .fetch_all(&*self.db)
        .await?;

        let mut processed = 0;
        let now = Utc::now();

        // Lock and process each due schedule in ITS OWN transaction, one at a time. The
        // previous code opened a transaction (holding a pool connection + row lock) for
        // every due schedule up front and only processed them afterward — with LIMIT 100
        // and a default pool of 25, the 26th begin() blocked until acquire_timeout and then
        // errored, so nothing ran, and meanwhile every pool connection was held, starving
        // the rest of the app. Holding a single transaction at a time avoids that.
        for (schedule_id,) in schedule_ids {
            let mut tx = self.db.begin().await?;

            let schedule: Option<ScheduleRecord> = sqlx::query_as(
                r#"
                SELECT id, organization_id, cron_expression, timezone, queue_name,
                       payload_template, priority, max_retries, timeout_seconds, tags,
                       next_run_at
                FROM schedules
                WHERE id = $1
                  AND is_active = TRUE
                  AND next_run_at IS NOT NULL
                  AND next_run_at <= NOW()
                FOR UPDATE SKIP LOCKED
                "#,
            )
            .bind(&schedule_id)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(schedule) = schedule else {
                // Already processed/locked by another worker instance.
                tx.rollback().await?;
                continue;
            };

            // Do not enqueue a queue name claim will reject (longer than 100
            // characters, or characters POST /jobs refuses). Advance the schedule
            // so a bad row does not stay due on every tick.
            if !crate::models::is_claimable_queue_name(&schedule.queue_name) {
                tx.rollback().await?;
                warn!(
                    schedule_id = %schedule.id,
                    org_id = %schedule.organization_id,
                    queue_name = %schedule.queue_name,
                    "Cron schedule queue name is not claimable"
                );
                let cron = CronSchedule::parse(&schedule.cron_expression).ok();
                let next_run = next_run_after_occurrence(
                    cron.as_ref(),
                    &schedule.timezone,
                    schedule.next_run_at,
                    Utc::now(),
                );
                let run_id = uuid::Uuid::new_v4().to_string();
                let _ = sqlx::query(
                    r#"
                    INSERT INTO schedule_runs (id, schedule_id, status, error_message, started_at, completed_at)
                    VALUES ($1, $2, 'failed', $3, $4, $4)
                    "#,
                )
                .bind(&run_id)
                .bind(&schedule.id)
                .bind("queue name is not claimable: use 1-100 letters, digits, '-', '_' or '.'")
                .bind(now)
                .execute(&*self.db)
                .await;
                let _ = sqlx::query(
                    "UPDATE schedules SET next_run_at = $2, updated_at = NOW() WHERE id = $1",
                )
                .bind(&schedule.id)
                .bind(next_run)
                .execute(&*self.db)
                .await;
                continue;
            }

            let cron = CronSchedule::parse(&schedule.cron_expression).ok();

            // Failure paths below store this. The success path recomputes it
            // from the database clock at commit: this value is the batch-start
            // clock, and a pass that outlasts the slot would otherwise store a
            // next_run_at that is already due.
            let next_run = next_run_after_occurrence(
                cron.as_ref(),
                &schedule.timezone,
                schedule.next_run_at,
                now,
            );

            // Catch-up policy: fires missed while the scheduler was down are
            // SKIPPED, not backfilled — the schedule runs once now and advances
            // to the next future occurrence. Backfilling would burst-enqueue an
            // unbounded number of stale jobs after long downtime. The skipped
            // occurrences are logged so the gap is visible to operators.
            if let (Some(cron), Some(stored_next)) = (cron.as_ref(), schedule.next_run_at) {
                let mut missed = 0u32;
                let mut t = stored_next;
                while let Some(fire) = cron.next_run_after_in_timezone(t, &schedule.timezone) {
                    if fire >= now || missed >= 100 {
                        break;
                    }
                    missed += 1;
                    t = fire;
                }
                if missed > 0 {
                    warn!(
                        schedule_id = %schedule.id,
                        org_id = %schedule.organization_id,
                        missed_fires = missed,
                        due_since = %stored_next,
                        "Skipping cron fires missed during scheduler downtime (catch-up policy: skip, run once now)"
                    );
                }
            }

            // Enforce plan limits BEFORE inserting cron jobs.
            // Important: cron-triggered jobs must count toward daily quota + payload limits.
            if let Err(e) = check_job_limits_generic(&self.db, &schedule.organization_id, 1).await {
                tx.rollback().await?;

                // The check could not run (a database error), which is not a
                // refusal: leave next_run_at as it is so the next tick fires
                // this occurrence, instead of recording a failed run and
                // losing it (CORE-8).
                if let LimitCheckError::Database(msg) = &e {
                    warn!(
                        schedule_id = %schedule.id,
                        org_id = %schedule.organization_id,
                        error = %msg,
                        "Cron schedule limit check failed; retrying on the next tick"
                    );
                    continue;
                }

                warn!(
                    schedule_id = %schedule.id,
                    org_id = %schedule.organization_id,
                    error = %e,
                    "Cron schedule blocked by plan job limits"
                );

                let run_id = uuid::Uuid::new_v4().to_string();
                let _ = sqlx::query(
                    r#"
                    INSERT INTO schedule_runs (id, schedule_id, status, error_message, started_at, completed_at)
                    VALUES ($1, $2, 'failed', $3, $4, $4)
                    "#,
                )
                .bind(&run_id)
                .bind(&schedule.id)
                .bind(e.to_string())
                .bind(now)
                .execute(&*self.db)
                .await;

                let _ = sqlx::query(
                    "UPDATE schedules SET next_run_at = $2, updated_at = NOW() WHERE id = $1",
                )
                .bind(&schedule.id)
                .bind(next_run)
                .execute(&*self.db)
                .await;

                continue;
            }

            let payload_json =
                serde_json::to_string(&schedule.payload_template).unwrap_or_default();
            if let Err(e) =
                check_payload_size_generic(&self.db, &schedule.organization_id, payload_json.len())
                    .await
            {
                tx.rollback().await?;

                if let LimitCheckError::Database(msg) = &e {
                    warn!(
                        schedule_id = %schedule.id,
                        org_id = %schedule.organization_id,
                        error = %msg,
                        "Cron schedule payload check failed; retrying on the next tick"
                    );
                    continue;
                }

                warn!(
                    schedule_id = %schedule.id,
                    org_id = %schedule.organization_id,
                    error = %e,
                    "Cron schedule blocked by payload size limits"
                );

                let run_id = uuid::Uuid::new_v4().to_string();
                let _ = sqlx::query(
                    r#"
                    INSERT INTO schedule_runs (id, schedule_id, status, error_message, started_at, completed_at)
                    VALUES ($1, $2, 'failed', $3, $4, $4)
                    "#,
                )
                .bind(&run_id)
                .bind(&schedule.id)
                .bind(e.to_string())
                .bind(now)
                .execute(&*self.db)
                .await;

                let _ = sqlx::query(
                    "UPDATE schedules SET next_run_at = $2, updated_at = NOW() WHERE id = $1",
                )
                .bind(&schedule.id)
                .bind(next_run)
                .execute(&*self.db)
                .await;

                continue;
            }

            // Reserve the daily quota slot BEFORE inserting the job. The
            // check_job_limits_generic call above only READS today's counter, so every
            // schedule firing on the same tick (and every scheduler replica) could see a
            // count under the cap, insert, and only then increment — overshooting
            // jobs_per_day by the size of the fan-out. Reserving first makes the decision
            // atomic: one fire wins each remaining slot, the rest are rejected below.
            let daily_limit = daily_jobs_limit(&self.db, &schedule.organization_id)
                .await
                .unwrap_or(-1);
            // Tracks whether a slot is actually held, so the abort paths below only refund
            // quota that was really taken (the counter-outage arm takes none).
            let mut quota_reserved = false;
            match try_increment_daily_jobs(&self.db, &schedule.organization_id, 1, daily_limit)
                .await
            {
                Ok(count) if count >= 0 => quota_reserved = true,
                Ok(_) => {
                    // Over the cap. Skip this fire the same way the limit checks above do:
                    // roll back, record the failed run, and STILL advance next_run_at.
                    // Leaving next_run_at in the past would make this schedule due on every
                    // 10s tick until midnight, so the scheduler would spin on it instead of
                    // moving on to the other due schedules.
                    tx.rollback().await?;

                    warn!(
                        schedule_id = %schedule.id,
                        org_id = %schedule.organization_id,
                        limit = daily_limit,
                        "Cron schedule blocked by daily job quota"
                    );

                    let run_id = uuid::Uuid::new_v4().to_string();
                    let _ = sqlx::query(
                        r#"
                        INSERT INTO schedule_runs (id, schedule_id, status, error_message, started_at, completed_at)
                        VALUES ($1, $2, 'failed', $3, $4, $4)
                        "#,
                    )
                    .bind(&run_id)
                    .bind(&schedule.id)
                    .bind(format!("jobs per day limit reached (limit {})", daily_limit))
                    .bind(now)
                    .execute(&*self.db)
                    .await;

                    let _ = sqlx::query(
                        "UPDATE schedules SET next_run_at = $2, updated_at = NOW() WHERE id = $1",
                    )
                    .bind(&schedule.id)
                    .bind(next_run)
                    .execute(&*self.db)
                    .await;

                    continue;
                }
                Err(e) => {
                    // Counter DB error: fire anyway, uncounted. A sick counter must not
                    // silently halt every cron schedule in the fleet — this matches the
                    // best-effort behaviour the blind increment had.
                    warn!(
                        error = %e,
                        org_id = %schedule.organization_id,
                        schedule_id = %schedule.id,
                        "Failed to reserve daily job quota for cron schedule; enqueueing without quota accounting"
                    );
                }
            }

            // Same queues lock as POST /jobs, held until this transaction
            // commits. A schedule normally already counts as its queue; this
            // catches a name that does not, so the insert cannot pass the cap
            // beside a concurrent first job.
            let refusal = match cron_new_queue_refusal(
                &mut tx,
                &schedule.organization_id,
                &schedule.queue_name,
            )
            .await
            {
                Ok(reason) => reason,
                Err(e) => {
                    tx.rollback().await?;
                    if quota_reserved {
                        if let Err(refund_err) =
                            refund_daily_jobs(&self.db, &schedule.organization_id, 1).await
                        {
                            warn!(
                                error = %refund_err,
                                org_id = %schedule.organization_id,
                                schedule_id = %schedule.id,
                                "Failed to refund daily job quota after cron queue check failed"
                            );
                        }
                    }
                    return Err(e);
                }
            };
            if let Some(reason) = refusal {
                tx.rollback().await?;
                if quota_reserved {
                    if let Err(refund_err) =
                        refund_daily_jobs(&self.db, &schedule.organization_id, 1).await
                    {
                        warn!(
                            error = %refund_err,
                            org_id = %schedule.organization_id,
                            schedule_id = %schedule.id,
                            "Failed to refund daily job quota after cron queue cap"
                        );
                    }
                }
                warn!(
                    schedule_id = %schedule.id,
                    org_id = %schedule.organization_id,
                    "Cron schedule blocked by queue limit"
                );
                let run_id = uuid::Uuid::new_v4().to_string();
                let _ = sqlx::query(
                    r#"
                    INSERT INTO schedule_runs (id, schedule_id, status, error_message, started_at, completed_at)
                    VALUES ($1, $2, 'failed', $3, $4, $4)
                    "#,
                )
                .bind(&run_id)
                .bind(&schedule.id)
                .bind(&reason)
                .bind(now)
                .execute(&*self.db)
                .await;
                let _ = sqlx::query(
                    "UPDATE schedules SET next_run_at = $2, updated_at = NOW() WHERE id = $1",
                )
                .bind(&schedule.id)
                .bind(next_run)
                .execute(&*self.db)
                .await;
                continue;
            }

            // Transaction already started with lock - create job from schedule
            let job_id = uuid::Uuid::new_v4().to_string();
            let run_id = uuid::Uuid::new_v4().to_string();

            let job_result = sqlx::query(
                r#"
                INSERT INTO jobs (
                    id, organization_id, queue_name, status, payload,
                    priority, max_retries, timeout_seconds, tags,
                    created_at, updated_at
                )
                VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, $8, $9, $9)
                "#,
            )
            .bind(&job_id)
            .bind(&schedule.organization_id)
            .bind(&schedule.queue_name)
            .bind(&schedule.payload_template)
            .bind(schedule.priority)
            .bind(schedule.max_retries)
            .bind(schedule.timeout_seconds)
            .bind(&schedule.tags)
            .bind(now)
            .execute(&mut *tx)
            .await;

            match job_result {
                Ok(_) => {
                    // The run row, the schedule bump and the commit are grouped so that any
                    // failure among them lands on one refund path: the transaction is
                    // discarded, so no job exists, and the slot reserved above would
                    // otherwise stay burned for the rest of the day.
                    let commit_result: Result<(), sqlx::Error> = async {
                        // clock_timestamp(), not NOW(): NOW() is this transaction's
                        // start, taken before the insert. A slow insert can outlast
                        // the slot computed from the batch clock, and storing that
                        // slot makes the next pass enqueue the same occurrence again.
                        let commit_at: chrono::DateTime<Utc> =
                            sqlx::query_scalar("SELECT clock_timestamp()")
                                .fetch_one(&mut *tx)
                                .await?;
                        let next_run = next_run_after_occurrence(
                            cron.as_ref(),
                            &schedule.timezone,
                            schedule.next_run_at,
                            commit_at,
                        );
                        // Record successful run
                        sqlx::query(
                            r#"
                        INSERT INTO schedule_runs (id, schedule_id, job_id, status, started_at, completed_at)
                        VALUES ($1, $2, $3, 'completed', $4, $4)
                        "#
                        )
                        .bind(&run_id)
                        .bind(&schedule.id)
                        .bind(&job_id)
                        .bind(now)
                        .execute(&mut *tx)
                        .await?;

                        // Update schedule - MUST succeed for transaction to commit
                        sqlx::query(
                            r#"
                        UPDATE schedules
                        SET last_run_at = $2, run_count = run_count + 1, next_run_at = $3, updated_at = $2
                        WHERE id = $1
                        "#
                        )
                        .bind(&schedule.id)
                        .bind(now)
                        .bind(next_run)
                        .execute(&mut *tx)
                        .await?;

                        // Commit transaction
                        tx.commit().await
                    }
                    .await;

                    if let Err(e) = commit_result {
                        // Refund with the dedicated helper: a negative increment would be
                        // ASSIGNED (not added) if it landed after the daily reset, handing
                        // the org a negative counter and free quota.
                        if quota_reserved {
                            if let Err(refund_err) =
                                refund_daily_jobs(&self.db, &schedule.organization_id, 1).await
                            {
                                warn!(
                                    error = %refund_err,
                                    org_id = %schedule.organization_id,
                                    schedule_id = %schedule.id,
                                    "Failed to refund daily job quota after cron fire failed to commit"
                                );
                            }
                        }
                        return Err(e.into());
                    }

                    processed += 1;
                    self.metrics.jobs_enqueued.inc();

                    // Notify queue with org context (outside transaction)
                    if let Some(ref cache) = self.cache {
                        let _ = cache
                            .publish(
                                &format!(
                                    "org:{}:queue:{}",
                                    schedule.organization_id, schedule.queue_name
                                ),
                                "cron_job_created",
                            )
                            .await;
                    }

                    self.outgoing_webhooks.spawn_dispatch(
                        schedule.organization_id.clone(),
                        "schedule.triggered".to_string(),
                        schedule.id.clone(),
                        serde_json::json!({
                            "schedule_id": schedule.id,
                            "job_id": job_id,
                            "queue_name": schedule.queue_name,
                            "source": "cron",
                        }),
                    );
                    self.outgoing_webhooks.spawn_dispatch(
                        schedule.organization_id.clone(),
                        "job.created".to_string(),
                        job_id.clone(),
                        serde_json::json!({
                            "job_id": job_id,
                            "queue_name": schedule.queue_name,
                            "priority": schedule.priority,
                            "status": "pending",
                            "source": "cron",
                            "schedule_id": schedule.id,
                        }),
                    );
                }
                Err(e) => {
                    // Rollback transaction
                    tx.rollback().await?;

                    // No job was created, so give the reserved slot back — otherwise every
                    // failed insert would permanently eat a job from the org's daily
                    // allowance. Use refund_daily_jobs, never a negative increment: that
                    // path ASSIGNS across a daily reset and would go negative.
                    if quota_reserved {
                        if let Err(refund_err) =
                            refund_daily_jobs(&self.db, &schedule.organization_id, 1).await
                        {
                            warn!(
                                error = %refund_err,
                                org_id = %schedule.organization_id,
                                schedule_id = %schedule.id,
                                "Failed to refund daily job quota after cron job insert failed"
                            );
                        }
                    }

                    error!(schedule_id = %schedule.id, error = %e, "Failed to create cron job");

                    // Record failed run (new transaction)
                    let _ = sqlx::query(
                        r#"
                        INSERT INTO schedule_runs (id, schedule_id, status, error_message, started_at, completed_at)
                        VALUES ($1, $2, 'failed', $3, $4, $4)
                        "#
                    )
                    .bind(&run_id)
                    .bind(&schedule.id)
                    .bind(e.to_string())
                    .bind(now)
                    .execute(&*self.db)
                    .await;

                    // Still update next_run_at to avoid getting stuck
                    let _ = sqlx::query(
                        "UPDATE schedules SET next_run_at = $2, updated_at = NOW() WHERE id = $1",
                    )
                    .bind(&schedule.id)
                    .bind(next_run)
                    .execute(&*self.db)
                    .await;
                }
            }
        }

        if processed > 0 {
            info!(count = processed, "Processed cron schedules");
        }

        Ok(())
    }

    /// Update job dependencies - unblock child jobs when parents complete
    ///
    /// This is a safety net to catch any jobs that weren't updated
    /// during parent completion (e.g., race conditions, server restarts)
    pub async fn update_job_dependencies(&self) -> Result<()> {
        // Safety net for the completion path. Set the flag from
        // `check_job_dependencies_met`, not from `parent_job_id` alone: a child
        // can also wait on other `job_dependencies` rows, and forcing TRUE made
        // claim run it (and made the cancel sweep skip it) while those were open.
        // NULL is claimable, so a child that is still blocked must become FALSE
        // rather than be left NULL. Rows already storing the function's answer
        // are skipped.
        // SECURITY: Include organization_id filter to ensure cross-tenant isolation
        let result = sqlx::query(
            r#"
            UPDATE jobs child
            SET
                dependencies_met = recomputed.met,
                updated_at = NOW()
            FROM (
                -- One function call per candidate (it used to run in SET and
                -- again in WHERE); VOLATILE keeps this subquery from being
                -- pulled up. A TRUE child with no job_dependencies rows is
                -- already right and is skipped before the function runs.
                SELECT c.id, check_job_dependencies_met(c.id) AS met
                FROM jobs c
                WHERE c.parent_job_id IS NOT NULL
                  AND c.status IN ('pending', 'scheduled')
                  AND (
                      c.dependencies_met IS NOT TRUE
                      OR EXISTS (SELECT 1 FROM job_dependencies d WHERE d.job_id = c.id)
                  )
                  AND EXISTS (
                      SELECT 1 FROM jobs parent
                      WHERE parent.id = c.parent_job_id
                        AND parent.organization_id = c.organization_id
                        AND parent.status = 'completed'
                  )
            ) recomputed
            WHERE
                child.id = recomputed.id
                AND child.status IN ('pending', 'scheduled')
                AND child.dependencies_met IS DISTINCT FROM recomputed.met
            "#,
        )
        .execute(&*self.db)
        .await?;

        let updated = result.rows_affected();
        if updated > 0 {
            info!(
                count = updated,
                "Recomputed child dependency flags after parent completion"
            );
        }

        // Also handle jobs where parent failed/deadlettered - these should be cancelled
        // or marked as blocked (policy decision - here we cancel them)
        // SECURITY: Include organization_id filter to ensure cross-tenant isolation
        let cancelled_children = self
            .cancel_doomed_jobs(PARENT_CANNOT_COMPLETE, PARENT_FAILED_CANCEL_REASON)
            .await?;

        if !cancelled_children.is_empty() {
            warn!(
                count = cancelled_children.len(),
                "Cancelled child jobs due to failed parent dependencies"
            );
            for (job_id, org_id, queue_name) in &cancelled_children {
                self.outgoing_webhooks.spawn_dispatch(
                    org_id.clone(),
                    "job.cancelled".to_string(),
                    job_id.clone(),
                    serde_json::json!({
                        "job_id": job_id,
                        "queue_name": queue_name,
                        "status": "cancelled",
                        "reason": "parent_failed",
                    }),
                );
            }
        }

        // Workflow jobs express dependencies via job_dependencies (not
        // parent_job_id), and the DB trigger only flips dependencies_met on
        // parent *completion* — so a failed/deadlettered/cancelled dependency
        // used to strand dependents in pending forever. Cancel jobs whose
        // dependencies can no longer be met, honoring dependency_mode:
        //   'all' — any dependency in a terminal-failure state is fatal;
        //   'any' — fatal only when no dependency can still complete.
        // Looped so multi-level chains cascade within one sweep.
        let mut workflow_cancelled = 0u64;
        // Loop invariants that make this safe, stated because they are load
        // bearing and not obvious: (a) each iteration commits before it
        // returns, so the rows it returns are durable before we dispatch
        // their webhooks; (b) a cancelled row leaves the `status IN
        // ('pending','scheduled')` predicate, so no row can be selected twice and
        // no duplicate `job.cancelled` webhook can fire. Relaxing either — e.g.
        // widening the status filter — reintroduces duplicate deliveries.
        for _ in 0..10 {
            let cancelled_batch = self
                .cancel_doomed_jobs(
                    DEPENDENCIES_CANNOT_COMPLETE,
                    DEPENDENCY_FAILED_CANCEL_REASON,
                )
                .await?;

            let batch = cancelled_batch.len() as u64;
            for (job_id, org_id, queue_name) in &cancelled_batch {
                self.outgoing_webhooks.spawn_dispatch(
                    org_id.clone(),
                    "job.cancelled".to_string(),
                    job_id.clone(),
                    serde_json::json!({
                        "job_id": job_id,
                        "queue_name": queue_name,
                        "status": "cancelled",
                        "reason": "dependency_failed",
                    }),
                );
            }
            workflow_cancelled += batch;
            if batch == 0 {
                break;
            }
        }

        if workflow_cancelled > 0 {
            warn!(
                count = workflow_cancelled,
                "Cancelled workflow jobs whose dependencies can no longer be met"
            );
        }

        // Rescue jobs whose blocker has become UNREACHABLE rather than failed.
        //
        // `job_dependencies.depends_on_job_id` is `REFERENCES jobs(id) ON DELETE
        // CASCADE`, so when retention deletes a parent job the dependency edge
        // disappears with it. The child is then left `dependencies_met = FALSE`
        // with no edges at all: the dequeue predicate skips it forever (it
        // requires `dependencies_met IS NULL OR = TRUE`), and the cancellation
        // sweep above skips it too because that requires an EXISTS over
        // `job_dependencies`. The job becomes invisible to both — permanently
        // pending, permanently counted against the org's `active_jobs` cap, with
        // no API-reachable way to clear it.
        //
        // A job with no dependency edges and no parent has nothing left to wait
        // for, so mark it runnable rather than cancelling it: if its blocker
        // genuinely completed (the common case — completion, then retention) the
        // job SHOULD run. The grace period is essential: `POST /jobs` inserts the
        // job first and writes its `job_dependencies` row immediately after, so a
        // job observed mid-creation would otherwise be unblocked before its edges
        // exist.
        let unblocked_orphans = sqlx::query(
            r#"
            UPDATE jobs child
            SET
                dependencies_met = TRUE,
                updated_at = NOW()
            WHERE
                child.status IN ('pending', 'scheduled')
                AND child.dependencies_met = FALSE
                AND child.parent_job_id IS NULL
                AND child.updated_at < NOW() - INTERVAL '1 hour'
                AND NOT EXISTS (
                    SELECT 1 FROM job_dependencies jd WHERE jd.job_id = child.id
                )
            "#,
        )
        .execute(&*self.db)
        .await?;

        if unblocked_orphans.rows_affected() > 0 {
            warn!(
                count = unblocked_orphans.rows_affected(),
                "Unblocked jobs whose dependency rows no longer exist (dependency job was deleted)"
            );
        }

        // A workflow starts when its first job is claimed. Nothing ever set
        // `started_at`, and `status` read `pending` until the progress trigger saw
        // a job finish. This is done here rather than in that trigger (which
        // locks the workflow row only on terminal step transitions): this
        // statement only moves `pending` to `running` and fills a NULL
        // started_at, so it never overwrites an outcome the trigger computed.
        // Workflows that finished within the last hour are included so one that
        // started and finished between two sweeps still gets its start time.
        let started = sqlx::query(
            r#"
            UPDATE workflows w
            SET
                status = CASE WHEN w.status = 'pending' THEN 'running' ELSE w.status END,
                started_at = COALESCE(
                    w.started_at,
                    (SELECT MIN(j.started_at) FROM jobs j WHERE j.workflow_id = w.id)
                )
            WHERE
                (
                    w.status = 'pending'
                    OR (
                        w.started_at IS NULL
                        AND (w.status = 'running' OR w.completed_at > NOW() - INTERVAL '1 hour')
                    )
                )
                AND EXISTS (
                    SELECT 1 FROM jobs j
                    WHERE j.workflow_id = w.id AND j.started_at IS NOT NULL
                )
            "#,
        )
        .execute(&*self.db)
        .await?;

        if started.rows_affected() > 0 {
            debug!(
                count = started.rows_affected(),
                "Marked workflows started by their first claimed job"
            );
        }

        // Close workflows stuck non-terminal with nothing left to run. The
        // progress trigger normally closes them; this repairs the ones it
        // missed: a step deleted or moved without a status transition, and
        // workflows left `running` before 0.1.131 by two steps completing at
        // the same time (CORE-1: each trigger run counted on a snapshot that
        // still showed the other step processing). Same outcome rule as the
        // trigger: 'failed' if a step failed or dead-lettered, else
        // 'cancelled' if a step was cancelled, else 'completed'.
        let terminated = sqlx::query(
            r#"
            UPDATE workflows w
            SET
                status = CASE
                    WHEN EXISTS (
                        SELECT 1 FROM jobs j
                        WHERE j.workflow_id = w.id AND j.status IN ('failed', 'deadletter')
                    ) THEN 'failed'
                    WHEN EXISTS (
                        SELECT 1 FROM jobs j
                        WHERE j.workflow_id = w.id AND j.status = 'cancelled'
                    ) THEN 'cancelled'
                    ELSE 'completed'
                END,
                completed_jobs = (
                    SELECT COUNT(*) FROM jobs j
                    WHERE j.workflow_id = w.id AND j.status = 'completed'
                ),
                failed_jobs = (
                    SELECT COUNT(*) FROM jobs j
                    WHERE j.workflow_id = w.id AND j.status IN ('failed', 'deadletter')
                ),
                completed_at = COALESCE(w.completed_at, NOW())
            WHERE
                w.status IN ('pending', 'running')
                AND EXISTS (SELECT 1 FROM jobs j WHERE j.workflow_id = w.id)
                AND NOT EXISTS (
                    SELECT 1 FROM jobs j
                    WHERE j.workflow_id = w.id
                      AND j.status IN ('pending', 'scheduled', 'processing')
                )
            "#,
        )
        .execute(&*self.db)
        .await?;

        if terminated.rows_affected() > 0 {
            warn!(
                count = terminated.rows_affected(),
                "Terminated workflows with no runnable jobs remaining"
            );
        }

        // workflow.completed / workflow.failed for every workflow that ended
        // since the last pass: just above, or in the progress trigger.
        if let Err(e) = crate::outgoing_webhooks::events::announce_workflow_outcomes(
            &self.db,
            &self.outgoing_webhooks,
        )
        .await
        {
            warn!(error = %e, "Failed to announce workflow outcomes");
        }

        Ok(())
    }

    /// Cleanup workers that haven't sent heartbeat
    pub async fn cleanup_stale_workers(&self) -> Result<()> {
        // Mark workers as offline if no heartbeat for 2 minutes
        let result = sqlx::query(
            r#"
            UPDATE workers
            SET status = 'offline'
            WHERE 
                status IN ('healthy', 'degraded', 'draining')
                AND last_heartbeat < NOW() - INTERVAL '2 minutes'
            "#,
        )
        .execute(&*self.db)
        .await?;

        let marked_offline = result.rows_affected();
        if marked_offline > 0 {
            warn!(count = marked_offline, "Marked stale workers as offline");
        }

        // Release jobs from offline workers with retry_count increment.
        // The organization check prevents a worker id collision from releasing
        // another tenant's job. History is written here, same as the deadletter
        // half of this sweep: the retry used to be invisible on the job timeline.
        let released: i64 = sqlx::query_scalar(
            r#"
            WITH released AS (
                UPDATE jobs
                SET
                    status = 'pending',
                    assigned_worker_id = NULL,
                    lease_id = NULL,
                    lease_expires_at = NULL,
                    retry_count = retry_count + 1,
                    last_error = 'Worker went offline',
                    updated_at = NOW()
                WHERE
                    status = 'processing'
                    AND retry_count < max_retries
                    -- A live lease means someone is still renewing it: worker and
                    -- job heartbeats are separate calls, and a worker busy in a
                    -- long job may miss worker heartbeats (the PHP SDK did) while
                    -- its job heartbeats keep the lease alive. Releasing such a job
                    -- ran it twice. Expired leases are recovered elsewhere.
                    AND (lease_expires_at IS NULL OR lease_expires_at <= NOW())
                    AND EXISTS (
                        SELECT 1 FROM workers w
                        WHERE w.id = jobs.assigned_worker_id
                          AND w.status = 'offline'
                          AND w.organization_id = jobs.organization_id
                    )
                RETURNING id, organization_id, retry_count
            ),
            history AS (
                INSERT INTO job_history (id, job_id, event_type, details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    id,
                    'retry_scheduled',
                    jsonb_build_object(
                        'error', 'Worker went offline',
                        'retry_count', retry_count,
                        'organization_id', organization_id
                    ),
                    NOW()
                FROM released
            )
            SELECT COUNT(*) FROM released
            "#,
        )
        .fetch_one(&*self.db)
        .await?;

        let released = released as u64;
        if released > 0 {
            warn!(
                count = released,
                "Released jobs from offline workers (will retry)"
            );
            self.metrics.jobs_retried.inc_by(released);

            // Notify Redis about released jobs with org context
            if let Some(ref cache) = self.cache {
                let released_queues: Vec<(String, String)> = sqlx::query_as(
                    r#"
                    SELECT DISTINCT organization_id, queue_name 
                    FROM jobs 
                    WHERE status = 'pending' 
                    AND last_error = 'Worker went offline'
                    AND updated_at > NOW() - INTERVAL '5 seconds'
                    "#,
                )
                .fetch_all(&*self.db)
                .await
                .unwrap_or_default();

                for (org_id, queue_name) in released_queues {
                    let _ = cache
                        .publish(
                            &format!("org:{}:queue:{}", org_id, queue_name),
                            "stale_worker_released",
                        )
                        .await;
                }
            }
        }

        // Move jobs that have exceeded max_retries to deadletter.
        //
        // This was the ONE dead-letter path of five that did not write a
        // `dead_letter_queue` audit row — and it covers the most interesting
        // cause, "the worker holding this job vanished". Those jobs showed up in
        // the DLQ view (which reads `jobs`) but left no record once retention
        // deleted the job row, while jobs that failed through the normal path in
        // the same incident stayed fully documented. Same single-statement CTE
        // shape as the expired-lease sweep above, so status and audit row cannot
        // half-apply. The job_history row and the announcement follow the
        // expired-lease sweep too.
        let deadlettered: Vec<DeadletteredJob> = sqlx::query_as(
            r#"
            WITH deadlettered AS (
                UPDATE jobs
                SET
                    status = 'deadletter',
                    assigned_worker_id = NULL,
                    lease_id = NULL,
                    lease_expires_at = NULL,
                    last_error = 'Max retries exceeded after worker went offline',
                    updated_at = NOW()
                WHERE
                    status = 'processing'
                    AND retry_count >= max_retries
                    -- Same live-lease guard as the release above: a job whose
                    -- lease is still being renewed is running, not abandoned.
                    AND (lease_expires_at IS NULL OR lease_expires_at <= NOW())
                    AND EXISTS (
                        SELECT 1 FROM workers w
                        WHERE w.id = jobs.assigned_worker_id
                          AND w.status = 'offline'
                          AND w.organization_id = jobs.organization_id
                    )
                RETURNING id, organization_id, queue_name, payload, retry_count,
                          completion_webhook, completion_webhook_secret
            ),
            dlq AS (
                INSERT INTO dead_letter_queue (
                    id, job_id, organization_id, queue_name, reason,
                    original_payload, error_details, created_at
                )
                SELECT
                    gen_random_uuid()::TEXT,
                    d.id,
                    d.organization_id,
                    d.queue_name,
                    'Max retries exceeded after worker went offline',
                    d.payload,
                    jsonb_build_object(
                        'final_error', 'Max retries exceeded after worker went offline',
                        'total_retries', d.retry_count
                    ),
                    NOW()
                FROM deadlettered d
            ),
            history AS (
                INSERT INTO job_history (id, job_id, event_type, details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    d.id,
                    'deadlettered',
                    jsonb_build_object(
                        'error', 'Max retries exceeded after worker went offline',
                        'total_retries', d.retry_count,
                        'organization_id', d.organization_id
                    ),
                    NOW()
                FROM deadlettered d
            )
            SELECT id, organization_id, queue_name, retry_count,
                   completion_webhook, completion_webhook_secret
            FROM deadlettered
            "#,
        )
        .fetch_all(&*self.db)
        .await?;

        if !deadlettered.is_empty() {
            warn!(
                count = deadlettered.len(),
                "Moved offline worker jobs to deadletter (max retries exceeded)"
            );
            self.metrics
                .jobs_deadlettered
                .inc_by(deadlettered.len() as u64);
            self.announce_deadlettered(
                &deadlettered,
                "Max retries exceeded after worker went offline",
            )
            .await;
        }

        // Cleanup old data based on each organization's plan tier + custom overrides
        // This respects per-org custom_limits overrides for job_retention_days and history_retention_days
        self.dead_letter_expired_retries().await?;
        let total_cleaned = self.cleanup_old_data_by_org().await?;
        if total_cleaned > 0 {
            info!(
                count = total_cleaned,
                "Cleaned up old data (tier-based retention with custom overrides)"
            );
        }

        Ok(())
    }

    /// Cancel the waiting jobs `doomed` describes (a condition on `child`) and
    /// return their id, organization and queue.
    ///
    /// The jobs they wait for are locked before the condition counts. A retry of
    /// such a job may be committing at this moment: judged by the state before
    /// it, the dependent was cancelled just after the retry had looked for
    /// cancelled dependents to bring back, and stayed cancelled for good. Now
    /// the retry comes first and the job is no longer doomed, or it waits, and
    /// then finds the dependent cancelled.
    async fn cancel_doomed_jobs(
        &self,
        doomed: &'static str,
        reason: &str,
    ) -> Result<Vec<(String, String, String)>> {
        let ids: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT child.id FROM jobs child WHERE {doomed} LIMIT 10000"
        )))
        .fetch_all(&*self.db)
        .await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut tx = self.db.begin().await?;
        sqlx::query(
            r#"
            SELECT 1 FROM jobs
            WHERE id IN (
                SELECT parent_job_id FROM jobs WHERE id = ANY($1)
                UNION
                SELECT depends_on_job_id FROM job_dependencies WHERE job_id = ANY($1)
            )
              AND status IN ('failed', 'deadletter', 'cancelled')
            ORDER BY id
            FOR SHARE
            "#,
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        // In id order, like a completion that releases its dependents.
        sqlx::query("SELECT 1 FROM jobs WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE")
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        let cancelled: Vec<(String, String, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                r#"
            UPDATE jobs child
            SET
                status = 'cancelled',
                last_error = $1,
                completed_at = NOW(),
                updated_at = NOW()
            WHERE child.id = ANY($2) AND {doomed}
            RETURNING child.id, child.organization_id, child.queue_name
            "#
            )))
            .bind(reason)
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?;
        record_cancelled(&mut tx, &cancelled, |(id, ..)| id, reason).await?;
        tx.commit().await?;
        Ok(cancelled)
    }

    /// Dead-letter jobs whose `expires_at` passed while they waited for a retry.
    ///
    /// No claim takes them any more, so they would stay active for ever. The
    /// expiry sweep used to delete them with their history: the work had
    /// failed and nobody heard of it.
    async fn dead_letter_expired_retries(&self) -> Result<()> {
        const REASON: &str = "Job expired before its next attempt";
        let expired: Vec<DeadletteredJob> = sqlx::query_as(
            r#"
            WITH expired AS (
                SELECT id, status, last_error
                FROM jobs
                WHERE expires_at IS NOT NULL
                  AND expires_at < NOW()
                  AND status IN ('pending', 'scheduled')
                  -- Not the ones the expiry sweep removes: these have run.
                  AND (started_at IS NOT NULL OR retry_count > 0)
                ORDER BY id
                LIMIT 10000
                FOR UPDATE SKIP LOCKED
            ),
            deadlettered AS (
                UPDATE jobs
                SET
                    status = 'deadletter',
                    -- The failure that made it wait is worth more than the deadline.
                    last_error = LEFT(
                        $1 || COALESCE('; last error: ' || expired.last_error, ''), 4096
                    ),
                    updated_at = NOW()
                FROM expired
                WHERE jobs.id = expired.id
                RETURNING jobs.id, jobs.organization_id, jobs.queue_name, jobs.payload,
                          jobs.last_error, jobs.retry_count, jobs.completion_webhook,
                          jobs.completion_webhook_secret, expired.status AS old_status
            ),
            dlq AS (
                INSERT INTO dead_letter_queue
                    (id, job_id, organization_id, queue_name, reason, original_payload, error_details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    id,
                    organization_id,
                    queue_name,
                    $1,
                    payload,
                    jsonb_build_object('final_error', last_error, 'total_retries', retry_count),
                    NOW()
                FROM deadlettered
            ),
            history AS (
                INSERT INTO job_history (id, job_id, event_type, details, created_at)
                SELECT
                    gen_random_uuid()::TEXT,
                    id,
                    'deadlettered',
                    jsonb_build_object(
                        'error', $1::TEXT,
                        'total_retries', retry_count,
                        'organization_id', organization_id
                    ),
                    NOW()
                FROM deadlettered
            )
            SELECT id, old_status, organization_id, queue_name, retry_count,
                   completion_webhook, completion_webhook_secret
            FROM deadlettered
            "#,
        )
        .bind(REASON)
        .fetch_all(&*self.db)
        .await?;

        if !expired.is_empty() {
            warn!(
                count = expired.len(),
                "Dead-lettered jobs that expired while waiting for a retry"
            );
            self.metrics.jobs_deadlettered.inc_by(expired.len() as u64);
            self.announce_deadlettered(&expired, REASON).await;
        }
        Ok(())
    }

    /// Cleanup old data respecting per-organization retention limits
    ///
    /// Uses JOIN-based queries for efficiency (single query per resource type).
    /// Plan tier retention: free=3d, starter=14d, pro=30d, enterprise=90d
    /// Custom limits can override via custom_limits.job_retention_days/history_retention_days.
    /// Overrides are read through `custom_retention_days()`, which returns NULL (plan
    /// default) for anything but a whole number of days in 0..=36500: a raw `::INT`
    /// cast of one org's bad value ("90", 1.5, 1e10) used to fail every statement
    /// here for every org, and -1 put the cutoff in the future and purged that
    /// org's completed jobs.
    async fn cleanup_old_data_by_org(&self) -> Result<u64> {
        let mut total_cleaned: u64 = 0;

        // The sweeps below run inside the scheduler loop, which also fires cron
        // schedules and recovers leases, so each one is a bounded batch: what
        // is left over goes on the next pass, five minutes later.
        //
        // Every DELETE that removes rows another request can still change picks
        // them with FOR UPDATE ... SKIP LOCKED. A plain `DELETE ... WHERE id IN
        // (SELECT ...)` checks the status and age only in the subselect: a job
        // a retry moved back to `pending` (or that failed again just now) after
        // the subselect read it was deleted all the same, because the DELETE
        // only waited for the retry's row lock and then re-checked `id IN`
        // against the list it already had. Locking in the subselect re-checks
        // the row's own conditions (status, age) against its newest version, so
        // a row that changed is left out; a row an open transaction is changing
        // right now is skipped, and the sweep never waits on it.

        // Old completed/failed/cancelled workflows go first, so the failed and
        // cancelled steps they kept (below) go in the same pass. A workflow
        // retry flips `failed` back to `running` while holding the row's lock,
        // so a workflow being retried is skipped or re-checked, not deleted.
        let result = sqlx::query(
            r#"
            DELETE FROM workflows
            WHERE id IN (
                SELECT w.id
                FROM workflows w
                JOIN organizations o ON w.organization_id = o.id
                WHERE w.status IN ('completed', 'failed', 'cancelled')
                  AND w.completed_at < NOW() - (
                    COALESCE(
                        custom_retention_days(o.custom_limits, 'job_retention_days'),
                        CASE o.plan_tier
                            WHEN 'enterprise' THEN 90
                            WHEN 'pro' THEN 30
                            WHEN 'starter' THEN 14
                            ELSE 3  -- free tier default
                        END
                    ) || ' days'
                  )::INTERVAL
                LIMIT 5000
                FOR UPDATE OF w SKIP LOCKED
            )
            "#,
        )
        .execute(&*self.db)
        .await?;

        let workflows_cleaned = result.rows_affected();
        if workflows_cleaned > 0 {
            debug!(
                count = workflows_cleaned,
                "Cleaned up old workflows (tier-based retention)"
            );
            total_cleaned += workflows_cleaned;
        }

        // Cleanup old completed/cancelled jobs using JOIN with organizations table
        // Uses CASE to determine retention based on plan_tier, with custom_limits override
        //
        // A cancelled workflow step stays while its workflow exists: a workflow
        // retry sets it back to pending, and the workflow's outcome counts it.
        let result = sqlx::query(
            r#"
            DELETE FROM jobs
            WHERE id = ANY(ARRAY(
                SELECT j.id
                FROM jobs j
                JOIN organizations o ON j.organization_id = o.id
                WHERE j.status IN ('completed', 'cancelled')
                  AND j.completed_at < NOW() - (
                    COALESCE(
                        custom_retention_days(o.custom_limits, 'job_retention_days'),
                        CASE o.plan_tier
                            WHEN 'enterprise' THEN 90
                            WHEN 'pro' THEN 30
                            WHEN 'starter' THEN 14
                            ELSE 3  -- free tier default
                        END
                    ) || ' days'
                  )::INTERVAL
                  AND (
                    j.status = 'completed'
                    OR NOT EXISTS (SELECT 1 FROM workflows w WHERE w.id = j.workflow_id)
                  )
                LIMIT $1
                FOR UPDATE OF j SKIP LOCKED
            ))
            "#,
        )
        .bind(RETENTION_JOB_BATCH)
        .execute(&*self.db)
        .await?;

        let jobs_cleaned = result.rows_affected();
        if jobs_cleaned > 0 {
            debug!(
                count = jobs_cleaned,
                "Cleaned up old jobs (tier-based retention)"
            );
            total_cleaned += jobs_cleaned;
        }

        // Failed and dead-lettered jobs follow the same job retention. They were
        // kept forever, full payload included, although the plan promises N days.
        // `updated_at` is when they failed: a terminal row is not touched again.
        //
        // Never while something still waits on one: deleting a job drops its
        // dependency edges and clears its children's parent_job_id, and a pending
        // dependent left without either is released as if its blocker had
        // completed. Nor while its workflow still exists, whatever its status: a
        // failed workflow can be retried until workflow retention removes it, and
        // the retry resets its failed steps and gates their dependents on them
        // again. A step deleted before that took its dependency edges with it,
        // so the retry ran the dependents straight away. The steps go once the
        // workflow is gone (the workflow sweep above runs first).
        let result = sqlx::query(
            r#"
            DELETE FROM jobs
            WHERE id = ANY(ARRAY(
                SELECT j.id
                FROM jobs j
                JOIN organizations o ON j.organization_id = o.id
                WHERE j.status IN ('failed', 'deadletter')
                  AND j.updated_at < NOW() - (
                    COALESCE(
                        custom_retention_days(o.custom_limits, 'job_retention_days'),
                        CASE o.plan_tier
                            WHEN 'enterprise' THEN 90
                            WHEN 'pro' THEN 30
                            WHEN 'starter' THEN 14
                            ELSE 3  -- free tier default
                        END
                    ) || ' days'
                  )::INTERVAL
                  AND NOT EXISTS (
                    SELECT 1
                    FROM job_dependencies jd
                    JOIN jobs c ON c.id = jd.job_id
                    WHERE jd.depends_on_job_id = j.id
                      AND c.status IN ('pending', 'scheduled', 'processing')
                  )
                  AND NOT EXISTS (
                    SELECT 1 FROM jobs c
                    WHERE c.parent_job_id = j.id
                      AND c.status IN ('pending', 'scheduled', 'processing')
                  )
                  AND NOT EXISTS (SELECT 1 FROM workflows w WHERE w.id = j.workflow_id)
                LIMIT $1
                FOR UPDATE OF j SKIP LOCKED
            ))
            "#,
        )
        .bind(RETENTION_JOB_BATCH)
        .execute(&*self.db)
        .await?;

        let failed_cleaned = result.rows_affected();
        if failed_cleaned > 0 {
            debug!(
                count = failed_cleaned,
                "Cleaned up old failed/dead-lettered jobs (tier-based retention)"
            );
            total_cleaned += failed_cleaned;
        }

        // The dead_letter_queue keeps a copy of each dead-lettered job's payload;
        // it is job data, so it follows job retention too. It was only ever
        // emptied by an explicit purge.
        let result = sqlx::query(
            r#"
            DELETE FROM dead_letter_queue
            WHERE id IN (
                SELECT d.id
                FROM dead_letter_queue d
                JOIN organizations o ON d.organization_id = o.id
                WHERE d.created_at < NOW() - (
                    COALESCE(
                        custom_retention_days(o.custom_limits, 'job_retention_days'),
                        CASE o.plan_tier
                            WHEN 'enterprise' THEN 90
                            WHEN 'pro' THEN 30
                            WHEN 'starter' THEN 14
                            ELSE 3  -- free tier default
                        END
                    ) || ' days'
                )::INTERVAL
                LIMIT 10000
            )
            "#,
        )
        .execute(&*self.db)
        .await?;

        let dlq_cleaned = result.rows_affected();
        if dlq_cleaned > 0 {
            debug!(
                count = dlq_cleaned,
                "Cleaned up old dead letter queue rows (tier-based retention)"
            );
            total_cleaned += dlq_cleaned;
        }

        // schedule_runs gained one row per cron fire (and per quota-blocked fire)
        // forever: 1,440 rows a day for a `* * * * *` schedule. A run record is
        // history, so it follows `history_retention_days`.
        let result = sqlx::query(SCHEDULE_RUNS_RETENTION_SQL)
            .execute(&*self.db)
            .await?;

        let runs_cleaned = result.rows_affected();
        if runs_cleaned > 0 {
            debug!(
                count = runs_cleaned,
                "Cleaned up old schedule runs (tier-based retention)"
            );
            total_cleaned += runs_cleaned;
        }

        // Workers that have been offline for a week are gone for good; their rows
        // only grew the table (a restart without a fixed worker id registers a new
        // row, and one with a fixed id simply registers again). One that still
        // holds a processing job is kept until the lease sweeps settle it, and
        // one that is registering again right now is skipped (the row lock).
        let result = sqlx::query(
            r#"
            DELETE FROM workers
            WHERE id IN (
                SELECT w.id
                FROM workers w
                WHERE w.status = 'offline'
                  AND w.last_heartbeat < NOW() - INTERVAL '7 days'
                  AND NOT EXISTS (
                    SELECT 1 FROM jobs j
                    WHERE j.assigned_worker_id = w.id
                      AND j.status = 'processing'
                  )
                LIMIT 10000
                FOR UPDATE OF w SKIP LOCKED
            )
            "#,
        )
        .execute(&*self.db)
        .await?;

        let workers_cleaned = result.rows_affected();
        if workers_cleaned > 0 {
            debug!(
                count = workers_cleaned,
                "Cleaned up workers offline for over 7 days"
            );
            total_cleaned += workers_cleaned;
        }

        // Cleanup old job history using JOIN
        let result = sqlx::query(
            r#"
            DELETE FROM job_history
            WHERE id IN (
                SELECT jh.id
                FROM job_history jh
                JOIN jobs j ON jh.job_id = j.id
                JOIN organizations o ON j.organization_id = o.id
                WHERE jh.created_at < NOW() - (
                    COALESCE(
                        custom_retention_days(o.custom_limits, 'history_retention_days'),
                        CASE o.plan_tier
                            WHEN 'enterprise' THEN 90
                            WHEN 'pro' THEN 30
                            WHEN 'starter' THEN 7
                            ELSE 1  -- free tier default
                        END
                    ) || ' days'
                )::INTERVAL
                LIMIT 10000
            )
            "#,
        )
        .execute(&*self.db)
        .await?;

        let history_cleaned = result.rows_affected();
        if history_cleaned > 0 {
            debug!(
                count = history_cleaned,
                "Cleaned up old job history (tier-based retention)"
            );
            total_cleaned += history_cleaned;
        }

        // Cleanup outgoing webhook delivery records.
        //
        // This table had NO retention at all: one row per delivery ATTEMPT, each
        // storing the full event envelope — i.e. a copy of the job payload,
        // bounded only by the 1 MiB plan cap. Only the newest 100 per webhook are
        // ever readable (`GET /outgoing-webhooks/{id}/deliveries` is
        // `LIMIT 100`), so everything older was write-only storage that also
        // silently retained customer payloads longer than the `jobs` retention
        // the plan promises. A delivery record is history, so it follows
        // `history_retention_days`, and it is batched like the sweeps above so it
        // cannot hold a long transaction.
        let result = sqlx::query(
            r#"
            DELETE FROM outgoing_webhook_deliveries
            WHERE id IN (
                SELECT d.id
                FROM outgoing_webhook_deliveries d
                JOIN outgoing_webhooks w ON d.webhook_id = w.id
                JOIN organizations o ON w.organization_id = o.id
                WHERE d.created_at < NOW() - (
                    COALESCE(
                        custom_retention_days(o.custom_limits, 'history_retention_days'),
                        CASE o.plan_tier
                            WHEN 'enterprise' THEN 90
                            WHEN 'pro' THEN 30
                            WHEN 'starter' THEN 7
                            ELSE 1  -- free tier default
                        END
                    ) || ' days'
                )::INTERVAL
                LIMIT 10000
            )
            "#,
        )
        .execute(&*self.db)
        .await?;

        let deliveries_cleaned = result.rows_affected();
        if deliveries_cleaned > 0 {
            debug!(
                count = deliveries_cleaned,
                "Cleaned up old outgoing webhook deliveries (tier-based retention)"
            );
            total_cleaned += deliveries_cleaned;
        }

        // Cleanup expired email login codes.
        //
        // Same class of unbounded growth: `email_login_codes` rows were only ever
        // inserted. `verify()` scans this table on every login attempt, so
        // letting it grow without bound slows authentication. Codes are useless
        // once expired; keep a day's tail for support/debugging.
        let result = sqlx::query(
            r#"
            DELETE FROM email_login_codes
            WHERE ctid IN (
                SELECT ctid FROM email_login_codes
                WHERE expires_at < NOW() - INTERVAL '1 day'
                LIMIT 10000
            )
            "#,
        )
        .execute(&*self.db)
        .await?;

        let codes_cleaned = result.rows_affected();
        if codes_cleaned > 0 {
            debug!(
                count = codes_cleaned,
                "Cleaned up expired email login codes"
            );
            total_cleaned += codes_cleaned;
        }

        // Cleanup old webhook deliveries using JOIN
        let result = sqlx::query(
            r#"
            DELETE FROM webhook_deliveries
            WHERE id IN (
                SELECT wd.id
                FROM webhook_deliveries wd
                JOIN organizations o ON wd.organization_id = o.id
                WHERE wd.created_at < NOW() - (
                    COALESCE(
                        custom_retention_days(o.custom_limits, 'history_retention_days'),
                        CASE o.plan_tier
                            WHEN 'enterprise' THEN 90
                            WHEN 'pro' THEN 30
                            WHEN 'starter' THEN 7
                            ELSE 1  -- free tier default
                        END
                    ) || ' days'
                )::INTERVAL
                LIMIT 10000
            )
            "#,
        )
        .execute(&*self.db)
        .await?;

        let webhooks_cleaned = result.rows_affected();
        if webhooks_cleaned > 0 {
            debug!(
                count = webhooks_cleaned,
                "Cleaned up old webhook deliveries (tier-based retention)"
            );
            total_cleaned += webhooks_cleaned;
        }

        // Cleanup jobs that have passed their expires_at timestamp
        // These are jobs created with explicit expiration (e.g., demo/temporary jobs)
        // They remain pending/scheduled but are never claimed, so delete them.
        // Only jobs that never started: one that ran is the record of that run.
        // A failed or dead-lettered job stays for the plan's retention, and a
        // waiting retry goes to the dead-letter queue (dead_letter_expired_retries).
        //
        // Children still waiting on an expiring parent are cancelled first: the
        // parent never ran, so they must not run either. Deleting the parent
        // only clears their `parent_job_id` (ON DELETE SET NULL), and an
        // orphaned, still-blocked job is otherwise released by the orphan sweep.
        let mut tx = self.db.begin().await?;
        let expired_ids: Vec<String> = sqlx::query_scalar(
            r#"
            SELECT id FROM jobs
            WHERE expires_at IS NOT NULL
              AND expires_at < NOW()
              AND status IN ('pending', 'scheduled')
              AND started_at IS NULL
              AND retry_count = 0
            LIMIT 10000
            FOR UPDATE SKIP LOCKED
            "#,
        )
        .fetch_all(&mut *tx)
        .await?;

        // (job id, org, queue, webhook reason). Parent-link children and
        // job_dependencies children are both announced; the delete trigger
        // cannot write the outbox, and it only sees rows still pending.
        let mut expired_children: Vec<(String, String, String, String)> = Vec::new();
        let mut expired_cleaned = 0;
        if !expired_ids.is_empty() {
            expired_children = sqlx::query_as(
                r#"
                UPDATE jobs child
                SET status = 'cancelled',
                    last_error = 'Parent job expired before it completed',
                    completed_at = NOW(),
                    updated_at = NOW()
                WHERE child.parent_job_id = ANY($1)
                  AND child.status IN ('pending', 'scheduled')
                  AND child.dependencies_met IS NOT TRUE
                  -- any-mode: a live job_dependencies alternative can still
                  -- complete, so this parent expiring is not fatal.
                  AND (
                      COALESCE(child.dependency_mode, 'all') <> 'any'
                      OR NOT EXISTS (
                          SELECT 1
                          FROM job_dependencies jd
                          JOIN jobs dep ON dep.id = jd.depends_on_job_id
                          WHERE jd.job_id = child.id
                            AND dep.organization_id = child.organization_id
                            AND NOT (dep.id = ANY($1))
                            AND dep.status NOT IN ('failed', 'deadletter', 'cancelled')
                      )
                  )
                RETURNING child.id, child.organization_id, child.queue_name,
                          'parent_expired'::TEXT
                "#,
            )
            .bind(&expired_ids)
            .fetch_all(&mut *tx)
            .await?;

            // Workflow dependents are job_dependencies rows, not parent_job_id.
            // Cancel them here, with the same any/all test as the dependency
            // sweep, so their job.cancelled is dispatched with the parent's.
            // An any-join is cancelled only when no dependency outside this
            // delete can still complete.
            let expired_dependents: Vec<(String, String, String, String)> = sqlx::query_as(
                r#"
                UPDATE jobs child
                SET status = 'cancelled',
                    last_error = (
                        SELECT 'Dependency job ' || dep.id || ' expired before it completed'
                        FROM job_dependencies jd
                        JOIN jobs dep ON dep.id = jd.depends_on_job_id
                        WHERE jd.job_id = child.id
                          AND dep.id = ANY($1)
                        ORDER BY dep.id
                        LIMIT 1
                    ),
                    completed_at = NOW(),
                    updated_at = NOW()
                WHERE child.status IN ('pending', 'scheduled')
                  AND child.dependencies_met IS NOT TRUE
                  AND EXISTS (
                      SELECT 1
                      FROM job_dependencies jd
                      WHERE jd.job_id = child.id
                        AND jd.depends_on_job_id = ANY($1)
                  )
                  AND (
                      COALESCE(child.dependency_mode, 'all') <> 'any'
                      OR NOT EXISTS (
                          SELECT 1
                          FROM job_dependencies jd
                          JOIN jobs dep ON dep.id = jd.depends_on_job_id
                          WHERE jd.job_id = child.id
                            AND dep.organization_id = child.organization_id
                            AND NOT (dep.id = ANY($1))
                            AND dep.status NOT IN ('failed', 'deadletter', 'cancelled')
                      )
                  )
                RETURNING child.id, child.organization_id, child.queue_name,
                          'dependency_expired'::TEXT
                "#,
            )
            .bind(&expired_ids)
            .fetch_all(&mut *tx)
            .await?;
            expired_children.extend(expired_dependents);
            record_cancelled(
                &mut tx,
                &expired_children,
                |(id, ..)| id,
                "A job it waits for expired before it completed",
            )
            .await?;

            // Captured before the delete: the rows are gone afterwards, and a
            // workflow with no jobs left never gets a status UPDATE.
            let workflow_ids: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT workflow_id FROM jobs WHERE id = ANY($1) AND workflow_id IS NOT NULL",
            )
            .bind(&expired_ids)
            .fetch_all(&mut *tx)
            .await?;

            expired_cleaned = sqlx::query("DELETE FROM jobs WHERE id = ANY($1)")
                .bind(&expired_ids)
                .execute(&mut *tx)
                .await?
                .rows_affected();

            // The progress trigger is AFTER UPDATE OF status, so deleting the
            // last open job never touches the workflow. The terminate sweep
            // also skips a workflow whose other jobs are all completed (it
            // requires a failed, dead-lettered or cancelled row). Finish every
            // affected workflow that has nothing left to run, with the same
            // status rule as update_workflow_progress. No rows left stays
            // cancelled: every job was removed before it could complete.
            let workflows_finished = sqlx::query(
                r#"
                UPDATE workflows w
                SET
                    completed_jobs = counts.completed::INT,
                    failed_jobs = counts.failed::INT,
                    -- A step the sweep deleted never ran, so a workflow with
                    -- fewer rows than total_jobs did not complete.
                    status = CASE
                        WHEN counts.total = 0 THEN 'cancelled'
                        WHEN counts.failed > 0 THEN 'failed'
                        WHEN counts.cancelled > 0 OR counts.total < w.total_jobs THEN 'cancelled'
                        ELSE 'completed'
                    END,
                    completed_at = COALESCE(w.completed_at, NOW())
                FROM (
                    SELECT
                        w2.id,
                        COUNT(j.id) AS total,
                        COUNT(j.id) FILTER (
                            WHERE j.status IN ('pending', 'scheduled', 'processing')
                        ) AS active,
                        COUNT(j.id) FILTER (WHERE j.status = 'completed') AS completed,
                        COUNT(j.id) FILTER (
                            WHERE j.status IN ('failed', 'deadletter')
                        ) AS failed,
                        COUNT(j.id) FILTER (WHERE j.status = 'cancelled') AS cancelled
                    FROM workflows w2
                    LEFT JOIN jobs j ON j.workflow_id = w2.id
                    WHERE w2.id = ANY($1)
                    GROUP BY w2.id
                ) counts
                WHERE w.id = counts.id
                  AND w.status IN ('pending', 'running')
                  AND counts.active = 0
                "#,
            )
            .bind(&workflow_ids)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if workflows_finished > 0 {
                debug!(
                    count = workflows_finished,
                    "Finished workflows whose last open job expired"
                );
            }
        }
        tx.commit().await?;

        for (job_id, org_id, queue_name, reason) in &expired_children {
            self.outgoing_webhooks.spawn_dispatch(
                org_id.clone(),
                "job.cancelled".to_string(),
                job_id.clone(),
                serde_json::json!({
                    "job_id": job_id,
                    "queue_name": queue_name,
                    "status": "cancelled",
                    "reason": reason,
                }),
            );
        }

        if expired_cleaned > 0 {
            debug!(
                count = expired_cleaned,
                "Cleaned up expired jobs (expires_at passed)"
            );
            total_cleaned += expired_cleaned;
        }

        Ok(total_cleaned)
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_scheduler_creation() {
        // Basic test to ensure struct can be created
        // Full integration tests use testcontainers
    }
}
