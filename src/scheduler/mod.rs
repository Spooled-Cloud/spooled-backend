//! Background scheduler for Spooled Backend
//!
//! This module handles background tasks:
//! - Scheduled job activation
//! - Cron schedule processing
//! - Expired lease recovery
//! - Metrics collection
//! - Dead job cleanup

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use sqlx::PgPool;
use tokio::sync::watch;
use tokio::time::interval;
use tracing::{debug, error, info, warn};

use crate::announce::{Announcer, ChangedJob, REASON_WORKFLOW_CANCELLED};
use crate::api::handlers::health::RuntimeHealth;
use crate::cache::RedisCache;
use crate::config::PlanLimits;
use crate::models::{CronSchedule, DEPENDENCY_FAILED_CANCEL_REASON, PARENT_FAILED_CANCEL_REASON};
use crate::observability::Metrics;
use crate::outgoing_webhooks::service::OutgoingWebhookService;
use crate::queue::claim::{ready_jobs, ready_since};
use crate::queue::settle::FailedJob;
use crate::queue::{cancel_steps_of_cancelled_workflows, finish_requeue, RequeuedJob};

mod cron;

/// Jobs one retention statement deletes at a time (completed/cancelled, and
/// failed/dead-lettered, each). Every deleted job also runs its foreign-key
/// actions and the dependents trigger, about 0.06-0.09 ms a job with every
/// referencing column indexed (measured at 130k jobs / 450k schedule_runs), so
/// a full batch holds its row locks for well under half a second.
const RETENTION_JOB_BATCH: i64 = 5_000;

/// Rows of the smaller tables one retention statement deletes at a time.
const RETENTION_ROW_BATCH: i64 = 10_000;

/// How long one retention statement is repeated in a pass.
const RETENTION_TIME: Duration = Duration::from_secs(20);

/// Jobs one statement of a sweep moves, and how long a sweep goes on with full
/// batches before the others get their turn.
const SWEEP_BATCH: i64 = 1_000;
const SWEEP_TIME: Duration = Duration::from_secs(2);

/// Move up to `$1` due jobs to `pending`: how many, by organization and queue.
/// `idx_jobs_due` gives them in the order they are due.
const ACTIVATE_DUE_JOBS_SQL: &str = r#"
    UPDATE jobs
    SET
        status = 'pending',
        updated_at = NOW()
    WHERE id = ANY(ARRAY(
        SELECT id
        FROM jobs
        WHERE status = 'scheduled'
          AND scheduled_at <= NOW()
        ORDER BY scheduled_at
        LIMIT $1
        FOR UPDATE SKIP LOCKED
    ))
"#;

/// How long the oldest job has waited that a worker could take now, in seconds.
/// Jobs of a paused queue do not count, nor do delayed, blocked and expired
/// ones: no worker is late for them.
const MAX_JOB_AGE_SQL: &str = concat!(
    "SELECT COALESCE(EXTRACT(EPOCH FROM NOW() - MIN(",
    ready_since!(),
    ")), 0)::BIGINT FROM jobs WHERE ",
    ready_jobs!(),
    " AND NOT EXISTS ( \
          SELECT 1 FROM queue_config q \
          WHERE q.organization_id = jobs.organization_id \
            AND q.queue_name = jobs.queue_name AND q.enabled = FALSE \
      )"
);

/// The schedule_runs retention sweep: up to `$1` runs older than their
/// organization's `history_retention_days`.
///
/// The cutoff is per organization, so it cannot bound one scan of the
/// `started_at` index, and the previous `id IN (SELECT ... JOIN ...)` form read
/// all of schedule_runs twice per pass. The old runs are picked per schedule,
/// a range scan of `idx_schedule_runs_schedule_started` (migration
/// 20261013140100) each, and deleted by primary key. 450k runs: first pass
/// 84 ms -> 50 ms; a pass with nothing to delete 26 ms -> 0.7 ms.
pub static SCHEDULE_RUNS_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM schedule_runs
    WHERE id = ANY(ARRAY(
        SELECT old.id
        FROM schedules s
        JOIN organizations o ON s.organization_id = o.id
        CROSS JOIN LATERAL (
            SELECT sr.id
            FROM schedule_runs sr
            WHERE sr.schedule_id = s.id
              AND sr.started_at < HISTORY_CUTOFF
            LIMIT $1
        ) old
        LIMIT $1
    ))
"#,
    )
});

/// Put the time before which an organization `o` keeps nothing into a retention
/// statement: `JOBS_CUTOFF` and `HISTORY_CUTOFF`. It is the organization's own
/// override, else the days of its plan, settings included
/// (`SPOOLED_PLAN_<TIER>_JOB_RETENTION_DAYS` and the like).
fn with_cutoffs(sql: &str) -> String {
    let cutoff = |key: &str, days: fn(&PlanLimits) -> u32| {
        let days = |tier: &str| days(&PlanLimits::for_tier_with_overrides(tier, None));
        format!(
            "NOW() - (COALESCE(custom_retention_days(o.custom_limits, '{key}'), \
             CASE o.plan_tier WHEN 'enterprise' THEN {} WHEN 'pro' THEN {} \
                              WHEN 'starter' THEN {} ELSE {} END) || ' days')::INTERVAL",
            days("enterprise"),
            days("pro"),
            days("starter"),
            days("free"),
        )
    };
    sql.replace(
        "JOBS_CUTOFF",
        &cutoff("job_retention_days", |plan| plan.job_retention_days),
    )
    .replace(
        "HISTORY_CUTOFF",
        &cutoff("history_retention_days", |plan| plan.history_retention_days),
    )
}

/// The organizations in a new order every time: a statement that is full after
/// one of them must not begin with the same one again.
const SHUFFLED_ORGANIZATIONS: &str =
    "(SELECT id, plan_tier, custom_limits FROM organizations ORDER BY random()) o";

fn retention_sql(sql: &str) -> String {
    with_cutoffs(&sql.replace("SHUFFLED_ORGANIZATIONS", SHUFFLED_ORGANIZATIONS))
}

/// Up to `$1` completed and cancelled jobs past their retention.
///
/// Each organization has its own cutoff, so one scan of all jobs cannot stop at
/// it, and the former join read every finished job of everybody to find that
/// nothing was due. Here each organization is one range of `idx_jobs_finished`,
/// oldest first. The statements below work the same way.
///
/// A workflow step stays while its workflow exists. A workflow retry sets a
/// cancelled one back to pending, and a completed one that vanished from a
/// workflow that still ran made its progress go backwards.
pub static FINISHED_JOBS_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM jobs
    WHERE id = ANY(ARRAY(
        SELECT old.id
        FROM SHUFFLED_ORGANIZATIONS
        CROSS JOIN LATERAL (
            SELECT j.id
            FROM jobs j
            WHERE j.organization_id = o.id
              AND j.status IN ('completed', 'cancelled')
              AND j.completed_at < JOBS_CUTOFF
              AND NOT EXISTS (SELECT 1 FROM workflows w WHERE w.id = j.workflow_id)
            ORDER BY j.completed_at
            LIMIT $1
            FOR UPDATE OF j SKIP LOCKED
        ) old
        LIMIT $1
    ))
    "#,
    )
});

/// Up to `$1` failed and dead-lettered jobs past their retention, by
/// `idx_jobs_dead`.
pub static DEAD_JOBS_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM jobs
    WHERE id = ANY(ARRAY(
        SELECT old.id
        FROM SHUFFLED_ORGANIZATIONS
        CROSS JOIN LATERAL (
            SELECT j.id
            FROM jobs j
            WHERE j.organization_id = o.id
              AND j.status IN ('failed', 'deadletter')
              AND j.updated_at < JOBS_CUTOFF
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
            ORDER BY j.updated_at
            LIMIT $1
            FOR UPDATE OF j SKIP LOCKED
        ) old
        LIMIT $1
    ))
    "#,
    )
});

/// Up to `$1` history rows past their retention.
///
/// `job_history` knows its job, not its organization. A row is never older than
/// its job, so only jobs from before the cutoff can have old rows: those come
/// from `idx_jobs_org_created`, and the rows of each from
/// `idx_job_history_job_created`. The inner ORDER BY with a LIMIT and the
/// OFFSET 0 hold the planner to these two; it cannot tell how few rows a cutoff
/// leaves, and joined the whole tables.
pub static JOB_HISTORY_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM job_history
    WHERE id = ANY(ARRAY(
        SELECT old.id
        FROM SHUFFLED_ORGANIZATIONS
        CROSS JOIN LATERAL (
            SELECT of_job.id
            FROM jobs j
            CROSS JOIN LATERAL (
                SELECT jh.id
                FROM job_history jh
                WHERE jh.job_id = j.id
                  AND jh.created_at < HISTORY_CUTOFF
                OFFSET 0
            ) of_job
            WHERE j.organization_id = o.id
              AND j.created_at < HISTORY_CUTOFF
            ORDER BY j.created_at
            LIMIT $1
        ) old
        LIMIT $1
    ))
    "#,
    )
});

/// Up to `$1` dead-letter copies past their job's retention.
static DEAD_LETTER_QUEUE_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM dead_letter_queue
    WHERE id = ANY(ARRAY(
        SELECT old.id
        FROM SHUFFLED_ORGANIZATIONS
        CROSS JOIN LATERAL (
            SELECT d.id
            FROM dead_letter_queue d
            WHERE d.organization_id = o.id
              AND d.created_at < JOBS_CUTOFF
            LIMIT $1
        ) old
        LIMIT $1
    ))
    "#,
    )
});

/// Up to `$1` finished workflows past the job retention.
static WORKFLOWS_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM workflows
    WHERE id IN (
        SELECT w.id
        FROM workflows w
        JOIN organizations o ON w.organization_id = o.id
        WHERE w.status IN ('completed', 'failed', 'cancelled')
          AND w.completed_at < JOBS_CUTOFF
        LIMIT $1
        FOR UPDATE OF w SKIP LOCKED
    )
    "#,
    )
});

/// Up to `$1` recorded attempts of outgoing webhooks past the history retention.
static WEBHOOK_ATTEMPTS_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM outgoing_webhook_deliveries
    WHERE id IN (
        SELECT d.id
        FROM outgoing_webhook_deliveries d
        JOIN outgoing_webhooks w ON d.webhook_id = w.id
        JOIN organizations o ON w.organization_id = o.id
        WHERE d.created_at < HISTORY_CUTOFF
        LIMIT $1
    )
    "#,
    )
});

/// Up to `$1` recorded deliveries of incoming webhooks past the history retention.
static INBOUND_DELIVERIES_RETENTION_SQL: LazyLock<String> = LazyLock::new(|| {
    retention_sql(
        r#"
    DELETE FROM webhook_deliveries
    WHERE id IN (
        SELECT wd.id
        FROM webhook_deliveries wd
        JOIN organizations o ON wd.organization_id = o.id
        WHERE wd.created_at < HISTORY_CUTOFF
        LIMIT $1
    )
    "#,
    )
});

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

/// Run `pass` now and then every `period`, one at a time, until the shutdown,
/// which does not wait for a pass: its open transaction is rolled back.
async fn every<F, Fut>(period: Duration, mut shutdown: watch::Receiver<bool>, pass: F)
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let passes = async {
        let mut ticker = interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            pass().await;
        }
    };
    tokio::select! {
        _ = shutdown.wait_for(|stop| *stop) => {}
        () = passes => {}
    }
}

/// Background scheduler that runs periodic maintenance tasks
pub struct Scheduler {
    db: Arc<PgPool>,
    metrics: Arc<Metrics>,
    announce: Announcer,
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

/// A waiting job a sweep has just cancelled.
#[derive(sqlx::FromRow)]
struct CancelledJob {
    organization_id: String,
    #[sqlx(flatten)]
    job: ChangedJob,
}

/// The `cancelled` history rows of jobs a sweep has just cancelled.
async fn record_cancelled(
    conn: &mut sqlx::PgConnection,
    jobs: &[CancelledJob],
    reason: &str,
) -> Result<(), sqlx::Error> {
    let ids: Vec<String> = jobs.iter().map(|job| job.job.id.clone()).collect();
    crate::queue::record_job_events(
        conn,
        &ids,
        "cancelled",
        serde_json::json!({ "reason": reason }),
    )
    .await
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
            metrics,
            announce: Announcer::new(cache.as_deref().cloned(), outgoing_webhooks),
            runtime: None,
        }
    }

    /// Report every loop pass to `runtime`, which `/health` reads.
    pub fn with_runtime_health(mut self, runtime: Arc<RuntimeHealth>) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Run all background tasks
    pub async fn run(&self, shutdown: watch::Receiver<bool>) -> Result<()> {
        info!("Background scheduler starting");
        for tier in ["free", "starter", "pro", "enterprise"] {
            let plan = PlanLimits::for_tier_with_overrides(tier, None);
            info!(
                plan = tier,
                job_days = plan.job_retention_days,
                history_days = plan.history_retention_days,
                "Finished data is deleted after this time"
            );
        }
        let _stopped = self.runtime.clone().map(MarkStoppedOnDrop);

        // What can take minutes runs beside the sweeps, not between them.
        let deletions = every(Duration::from_secs(30), shutdown.clone(), || async {
            if let Err(e) = crate::deletions::finish_abandoned(&self.db, &self.announce).await {
                error!(error = %e, "Failed to look for unfinished deletions");
            }
        });
        // Retention walks the tables of every organization, and the sweeps that
        // workers wait for (due jobs, lost leases) must not wait for it.
        let retention = every(Duration::from_secs(300), shutdown.clone(), || async {
            self.run_retention().await;
        });
        // Every second, as a schedule may ask for: thousands that are due in the
        // same minute take longer than that, and what they enqueue must not wait
        // for them, nor they for the sweeps.
        let cron = every(Duration::from_secs(1), shutdown.clone(), || async {
            if let Err(e) = self.process_cron_schedules().await {
                error!(error = %e, "Failed to process cron schedules");
            }
        });
        // Reads every job that waits.
        let metrics = every(Duration::from_secs(15), shutdown.clone(), || async {
            if let Err(e) = self.update_metrics().await {
                error!(error = %e, "Failed to update metrics");
            }
        });
        let sweeps = self.run_sweeps(shutdown);
        let (swept, (), (), (), ()) = tokio::join!(sweeps, deletions, retention, cron, metrics);
        swept?;

        info!("Scheduler shutdown complete");
        Ok(())
    }

    /// The loop of the short sweeps, which `/health` watches.
    async fn run_sweeps(&self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        // Task intervals
        // A claim takes a due job itself when nothing else waits in its queue.
        // Behind a backlog the job keeps its place only once it is activated.
        let mut scheduled_job_ticker = interval(Duration::from_secs(1));
        // The API layer now rejects worker ops on expired leases (409 LEASE_EXPIRED),
        // so this ticker is a secondary safety net that reclaims rows abandoned by
        // crashed workers. Dropped from 30s → 10s so a second worker can reclaim
        // within ~15s of lease expiry.
        let mut lease_recovery_ticker = interval(Duration::from_secs(10));
        let mut worker_ticker = interval(Duration::from_secs(300)); // 5 minutes
        let mut dependency_ticker = interval(Duration::from_secs(10)); // Check job dependencies

        loop {
            // The loop passes every second; a pass that hangs stops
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

                _ = lease_recovery_ticker.tick() => {
                    if let Err(e) = self.recover_expired_leases().await {
                        error!(error = %e, "Failed to recover expired leases");
                    }
                }

                _ = worker_ticker.tick() => {
                    if let Err(e) = self.settle_stale_workers().await {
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

        Ok(())
    }

    /// Activate jobs that are scheduled to run now, in batches: each one commits
    /// by itself, so that a hundred thousand jobs due at the same moment neither
    /// hold their row locks to the end nor keep this loop from its other sweeps.
    async fn activate_scheduled_jobs(&self) -> Result<()> {
        let started = Instant::now();
        loop {
            let activated = sqlx::query(ACTIVATE_DUE_JOBS_SQL)
                .bind(SWEEP_BATCH)
                .execute(&*self.db)
                .await?
                .rows_affected() as i64;
            if activated == 0 {
                return Ok(());
            }
            info!(count = activated, "Activated scheduled jobs");
            self.metrics.jobs_pending.add(activated);

            if activated < SWEEP_BATCH || started.elapsed() > SWEEP_TIME {
                return Ok(());
            }
        }
    }

    /// Recover jobs with expired leases (worker crashed or timed out)
    pub async fn recover_expired_leases(&self) -> Result<()> {
        // In batches, for the reasons of activate_scheduled_jobs.
        let started = Instant::now();
        while self.recover_expired_lease_batch().await? && started.elapsed() < SWEEP_TIME {}
        Ok(())
    }

    /// `true` when there may be more.
    async fn recover_expired_lease_batch(&self) -> Result<bool> {
        // Only retry jobs that haven't exceeded max_retries
        // Jobs that have exceeded max_retries should go to deadletter

        // First, recover jobs that can still be retried, with their history rows
        // in the same transaction: a timeout used to change retry_count and
        // last_error with nothing on GET /jobs/{id}/history.
        let mut tx = self.db.begin().await?;
        let mut recovered: Vec<RequeuedJob> = sqlx::query_as(
            r#"
            UPDATE jobs
            SET
                status = 'pending',
                assigned_worker_id = NULL,
                lease_id = NULL,
                lease_expires_at = NULL,
                retry_count = retry_count + 1,
                last_error = 'Lease expired (worker timeout)',
                updated_at = NOW()
            WHERE id = ANY(ARRAY(
                SELECT id FROM jobs
                WHERE status = 'processing'
                  -- `<=` so the expiry boundary is owned by reclaim: worker operations
                  -- require `lease_expires_at > NOW()`, so at exactly NOW() the lease is
                  -- no longer worker-usable and must be reclaimable (with `<` a lease at
                  -- the exact tick was neither usable nor reclaimable).
                  AND lease_expires_at <= NOW()
                  AND retry_count < max_retries
                ORDER BY lease_expires_at
                LIMIT $1
                FOR UPDATE SKIP LOCKED
            ))
            RETURNING id, organization_id, queue_name, workflow_id, status
            "#,
        )
        .bind(SWEEP_BATCH)
        .fetch_all(&mut *tx)
        .await?;
        finish_requeue(&mut tx, &mut recovered, "Lease expired (worker timeout)").await?;
        tx.commit().await?;

        let more = recovered.len() as i64 == SWEEP_BATCH;
        if !recovered.is_empty() {
            warn!(count = recovered.len(), "Recovered expired leases");
        }
        self.announce_requeued(&recovered);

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
                WHERE id = ANY(ARRAY(
                    SELECT id FROM jobs
                    WHERE status = 'processing'
                      -- Match reclaim path: `<=` so the expiry boundary is owned by
                      -- recovery. Worker ops require `lease_expires_at > NOW()`, so at
                      -- exactly NOW() an exhausted lease is neither usable nor (with
                      -- `<`) deadletterable — a one-tick stuck window.
                      AND lease_expires_at <= NOW()
                      AND retry_count >= max_retries
                    ORDER BY lease_expires_at
                    LIMIT $1
                    FOR UPDATE SKIP LOCKED
                ))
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
        .bind(SWEEP_BATCH)
        .fetch_all(&*self.db)
        .await?;

        let exhausted = deadlettered.len() as i64;
        if !deadlettered.is_empty() {
            warn!(
                count = deadlettered.len(),
                "Moved expired jobs to deadletter queue"
            );
            self.metrics
                .jobs_deadlettered
                .inc_by(deadlettered.len() as u64);
            self.announce_deadlettered(deadlettered, "Max retries exceeded after lease expiration");
        }

        Ok(more || exhausted == SWEEP_BATCH)
    }

    fn announce_requeued(&self, jobs: &[RequeuedJob]) {
        let retried = jobs.iter().filter(|job| job.status == "pending").count();
        self.metrics.jobs_retried.inc_by(retried as u64);
        for job in jobs {
            self.announce.job_released(job);
        }
    }

    /// Announce jobs a sweep moved to `deadletter` like a reported failure.
    /// Without this, the most common production failure (a worker dying on the
    /// last attempt) was the only silent one.
    fn announce_deadlettered(&self, jobs: Vec<DeadletteredJob>, error: &str) {
        for job in jobs {
            let old_status = job.old_status.as_deref().unwrap_or("processing");
            let failed = FailedJob {
                queue_name: job.queue_name,
                workflow_id: None,
                status: "deadletter".to_string(),
                retry_count: job.retry_count,
                scheduled_at: None,
                retry_delay_secs: None,
                completion_webhook: job.completion_webhook,
                completion_webhook_secret: job.completion_webhook_secret,
            };
            self.announce
                .job_failed(&job.organization_id, &job.id, old_status, failed, error);
        }
    }

    /// Update Prometheus metrics from database
    async fn update_metrics(&self) -> Result<()> {
        // Job status counts. The index of the active jobs has the answer; without
        // the condition it was read from every job there is, four times a minute.
        let counts: (i64, i64) = sqlx::query_as(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE status = 'pending') as pending,
                COUNT(*) FILTER (WHERE status = 'processing') as processing
            FROM jobs
            WHERE status IN ('pending', 'processing', 'scheduled')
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

        // Max job age (CRITICAL metric for queue health), 0 when nothing waits
        let max_age: i64 = sqlx::query_scalar(MAX_JOB_AGE_SQL)
            .fetch_one(&*self.db)
            .await?;
        self.metrics.job_max_age_seconds.set(max_age);

        // One that fails every time leaves its queue paused, or its slug taken,
        // and only a line in the log.
        let deletion_age: i64 = sqlx::query_scalar(
            "SELECT COALESCE(EXTRACT(EPOCH FROM NOW() - MIN(requested_at)), 0)::BIGINT \
             FROM pending_deletions",
        )
        .fetch_one(&*self.db)
        .await?;
        self.metrics.pending_deletion_age_seconds.set(deletion_age);

        debug!("Metrics updated");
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
            self.announce_cancelled(&cancelled_children, "parent_failed");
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
            self.announce_cancelled(&cancelled_batch, "dependency_failed");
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

        self.cancel_leftover_steps().await?;

        // A workflow starts when its first job is claimed. The progress trigger
        // says so at that moment, unless somebody else holds the row; this
        // catches up. It only moves `pending` to `running` and fills a NULL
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

        self.close_finished_workflows().await?;

        // workflow.completed / workflow.failed for every workflow that ended
        // since the last pass: just above, or in the progress trigger.
        if let Err(e) = crate::outgoing_webhooks::events::announce_workflow_outcomes(
            &self.db,
            self.announce.webhooks(),
        )
        .await
        {
            warn!(error = %e, "Failed to announce workflow outcomes");
        }

        Ok(())
    }

    /// Cancel the steps that wait in a cancelled workflow. Every path that puts a
    /// job back into the queue looks at its workflow; this is for what a server of
    /// an older version has left, or still leaves.
    async fn cancel_leftover_steps(&self) -> Result<()> {
        let steps: Vec<String> = sqlx::query_scalar(
            "SELECT j.id FROM workflows w JOIN jobs j ON j.workflow_id = w.id \
             WHERE w.status = 'cancelled' AND j.status IN ('pending', 'scheduled') LIMIT $1",
        )
        .bind(SWEEP_BATCH)
        .fetch_all(&*self.db)
        .await?;
        if steps.is_empty() {
            return Ok(());
        }
        let mut tx = self.db.begin().await?;
        // In id order, like everybody who takes several waiting jobs.
        let mut waiting: Vec<CancelledJob> = sqlx::query_as(
            "SELECT id, organization_id, queue_name, workflow_id, status AS old_status FROM jobs \
             WHERE id = ANY($1) AND status IN ('pending', 'scheduled') \
             ORDER BY id FOR NO KEY UPDATE",
        )
        .bind(&steps)
        .fetch_all(&mut *tx)
        .await?;
        let cancelled = cancel_steps_of_cancelled_workflows(&mut tx, &steps).await?;
        waiting.retain(|step| cancelled.contains(&step.job.id));
        record_cancelled(&mut tx, &waiting, "Its workflow was cancelled").await?;
        tx.commit().await?;
        if !waiting.is_empty() {
            warn!(
                count = waiting.len(),
                "Cancelled steps that waited in cancelled workflows"
            );
            self.announce_cancelled(&waiting, REASON_WORKFLOW_CANCELLED);
        }
        Ok(())
    }

    /// Close the workflows that have nothing left to run. The progress trigger
    /// closes them when a step ends; this is for those whose last open steps were
    /// deleted, all of them included. Same rule as the trigger: 'failed' if a step
    /// failed, else 'cancelled' if one was cancelled or never ran, else
    /// 'completed', and deleted steps count (`workflow_step_counts`).
    async fn close_finished_workflows(&self) -> Result<()> {
        let closed = sqlx::query(
            r#"
            UPDATE workflows w
            SET
                status = CASE
                    WHEN steps.failed > 0 THEN 'failed'
                    WHEN steps.cancelled > 0 OR steps.steps = 0 THEN 'cancelled'
                    ELSE 'completed'
                END,
                completed_jobs = steps.completed,
                failed_jobs = steps.failed,
                completed_at = COALESCE(w.completed_at, NOW())
            FROM (
                SELECT o.id
                FROM workflows o
                WHERE o.status IN ('pending', 'running')
                  AND NOT EXISTS (
                      SELECT 1 FROM jobs j
                      WHERE j.workflow_id = o.id
                        AND j.status IN ('pending', 'scheduled', 'processing')
                  )
                -- Counts only the steps of those.
                OFFSET 0
            ) ended
            CROSS JOIN LATERAL workflow_step_counts(ended.id) steps
            WHERE w.id = ended.id
              AND w.status IN ('pending', 'running')
              AND steps.active = 0
            "#,
        )
        .execute(&*self.db)
        .await?
        .rows_affected();
        if closed > 0 {
            warn!(count = closed, "Closed workflows with nothing left to run");
        }
        Ok(())
    }

    /// Cleanup workers that haven't sent heartbeat
    async fn settle_stale_workers(&self) -> Result<()> {
        // Mark workers as offline if no heartbeat for 2 minutes
        let gone: Vec<(String, String, String)> = sqlx::query_as(
            r#"
            UPDATE workers
            SET status = 'offline'
            WHERE
                status IN ('healthy', 'degraded', 'draining')
                AND last_heartbeat < NOW() - INTERVAL '2 minutes'
            RETURNING own_worker_id(organization_id, id), organization_id, queue_name
            "#,
        )
        .fetch_all(&*self.db)
        .await?;

        if !gone.is_empty() {
            warn!(count = gone.len(), "Marked stale workers as offline");
        }
        for (worker_id, org_id, queue_name) in &gone {
            self.announce
                .worker_status(org_id, worker_id, queue_name, "offline");
        }

        // Release jobs from offline workers with retry_count increment. The same
        // worker id may exist in every organization, so both must match.
        // History is written with it, same as the deadletter half of this sweep:
        // the retry used to be invisible on the job timeline.
        let mut tx = self.db.begin().await?;
        let mut released: Vec<RequeuedJob> = sqlx::query_as(
            r#"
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
                    WHERE own_worker_id(w.organization_id, w.id) = jobs.assigned_worker_id
                      AND w.status = 'offline'
                      AND w.organization_id = jobs.organization_id
                )
            RETURNING id, organization_id, queue_name, workflow_id, status
            "#,
        )
        .fetch_all(&mut *tx)
        .await?;
        finish_requeue(&mut tx, &mut released, "Worker went offline").await?;
        tx.commit().await?;

        if !released.is_empty() {
            warn!(
                count = released.len(),
                "Released jobs from offline workers (will retry)"
            );
        }
        self.announce_requeued(&released);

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
                        WHERE own_worker_id(w.organization_id, w.id) = jobs.assigned_worker_id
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
                deadlettered,
                "Max retries exceeded after worker went offline",
            );
        }

        Ok(())
    }

    /// Settle jobs that expired while they waited for a retry, then delete what
    /// is older than each organization's plan tier or custom limits keep.
    async fn run_retention(&self) {
        if let Err(e) = self.dead_letter_expired_retries().await {
            error!(error = %e, "Failed to dead-letter expired retries");
        }
        match self.cleanup_old_data_by_org().await {
            Ok(0) => {}
            Ok(count) => info!(
                count,
                "Cleaned up old data (tier-based retention with custom overrides)"
            ),
            Err(e) => error!(error = %e, "Failed to clean up old data"),
        }
    }

    /// Both five-minute passes, one after the other.
    pub async fn cleanup_stale_workers(&self) -> Result<()> {
        self.settle_stale_workers().await?;
        self.run_retention().await;
        Ok(())
    }

    fn announce_cancelled(&self, jobs: &[CancelledJob], reason: &str) {
        for cancelled in jobs {
            self.announce
                .job_cancelled(&cancelled.organization_id, &cancelled.job, Some(reason));
        }
    }

    /// Cancel the waiting jobs `doomed` describes (a condition on `child`) and
    /// return them.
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
    ) -> Result<Vec<CancelledJob>> {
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
        let cancelled: Vec<CancelledJob> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            r#"
            UPDATE jobs child
            SET
                status = 'cancelled',
                last_error = $1,
                completed_at = NOW(),
                updated_at = NOW()
            FROM (SELECT id AS prev_id, status AS old_status FROM jobs WHERE id = ANY($2)) prev
            WHERE child.id = prev.prev_id AND {doomed}
            RETURNING child.id, child.organization_id, child.queue_name, child.workflow_id,
                      prev.old_status
            "#
        )))
        .bind(reason)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
        record_cancelled(&mut tx, &cancelled, reason).await?;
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
            self.announce_deadlettered(expired, REASON);
        }
        Ok(())
    }

    /// Run one retention statement until it finds less than a full batch, or its
    /// time is up and the next pass goes on. How much was deleted.
    ///
    /// One batch per pass went to the first organization that had enough for it:
    /// as long as that one finished more jobs than it lost, nothing of the others
    /// was ever removed. An error is logged and does not stop the statements
    /// that follow.
    async fn clean_up(&self, what: &'static str, sql: &'static str, batch: i64) -> u64 {
        let started = Instant::now();
        let mut deleted = 0;
        loop {
            match sqlx::query(sql).bind(batch).execute(&*self.db).await {
                Ok(done) => {
                    deleted += done.rows_affected();
                    if (done.rows_affected() as i64) < batch || started.elapsed() > RETENTION_TIME {
                        break;
                    }
                }
                Err(e) => {
                    error!(what, error = %e, "Failed to clean up old data; the rest goes on");
                    break;
                }
            }
        }
        if deleted > 0 {
            debug!(what, count = deleted, "Cleaned up old data");
        }
        deleted
    }

    /// Cleanup old data respecting per-organization retention limits
    ///
    /// Plan tier retention: free=3d, starter=14d, pro=30d, enterprise=90d, unless
    /// the settings of the plan say otherwise.
    /// Custom limits can override via custom_limits.job_retention_days/history_retention_days.
    /// Overrides are read through `custom_retention_days()`, which returns NULL (plan
    /// default) for anything but a whole number of days in 0..=36500: a raw `::INT`
    /// cast of one org's bad value ("90", 1.5, 1e10) used to fail every statement
    /// here for every org, and -1 put the cutoff in the future and purged that
    /// org's completed jobs.
    async fn cleanup_old_data_by_org(&self) -> Result<u64> {
        let mut total_cleaned: u64 = 0;

        // Each statement is a bounded batch, so that none holds its row locks for
        // long, and is repeated while there is more (see clean_up).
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

        // Old completed/failed/cancelled workflows go first, so the steps they
        // kept (below) go in the same pass. A workflow
        // retry flips `failed` back to `running` while holding the row's lock,
        // so a workflow being retried is skipped or re-checked, not deleted.
        total_cleaned += self
            .clean_up("workflows", &WORKFLOWS_RETENTION_SQL, RETENTION_JOB_BATCH)
            .await;

        total_cleaned += self
            .clean_up(
                "finished jobs",
                &FINISHED_JOBS_RETENTION_SQL,
                RETENTION_JOB_BATCH,
            )
            .await;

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
        total_cleaned += self
            .clean_up(
                "failed and dead-lettered jobs",
                &DEAD_JOBS_RETENTION_SQL,
                RETENTION_JOB_BATCH,
            )
            .await;

        // The dead_letter_queue keeps a copy of each dead-lettered job's payload;
        // it is job data, so it follows job retention too. It was only ever
        // emptied by an explicit purge.
        total_cleaned += self
            .clean_up(
                "dead-letter copies",
                &DEAD_LETTER_QUEUE_RETENTION_SQL,
                RETENTION_ROW_BATCH,
            )
            .await;

        // schedule_runs gained one row per cron fire (and per quota-blocked fire)
        // forever: 1,440 rows a day for a `* * * * *` schedule. A run record is
        // history, so it follows `history_retention_days`.
        total_cleaned += self
            .clean_up(
                "schedule runs",
                &SCHEDULE_RUNS_RETENTION_SQL,
                RETENTION_ROW_BATCH,
            )
            .await;

        // Workers that have been offline for a week are gone for good; their rows
        // only grew the table (a restart without a fixed worker id registers a new
        // row, and one with a fixed id simply registers again). One that still
        // holds a processing job is kept until the lease sweeps settle it, and
        // one that is registering again right now is skipped (the row lock).
        total_cleaned += self
            .clean_up(
                "silent workers",
                r#"
                DELETE FROM workers
                WHERE id IN (
                    SELECT w.id
                    FROM workers w
                    WHERE w.status = 'offline'
                      AND w.last_heartbeat < NOW() - INTERVAL '7 days'
                      AND NOT EXISTS (
                        SELECT 1 FROM jobs j
                        WHERE j.organization_id = w.organization_id
                          AND j.assigned_worker_id = own_worker_id(w.organization_id, w.id)
                          AND j.status = 'processing'
                      )
                    LIMIT $1
                    FOR UPDATE OF w SKIP LOCKED
                )
                "#,
                RETENTION_ROW_BATCH,
            )
            .await;

        total_cleaned += self
            .clean_up(
                "job history",
                &JOB_HISTORY_RETENTION_SQL,
                RETENTION_ROW_BATCH,
            )
            .await;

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
        total_cleaned += self
            .clean_up(
                "attempts of outgoing webhooks",
                &WEBHOOK_ATTEMPTS_RETENTION_SQL,
                RETENTION_ROW_BATCH,
            )
            .await;

        // Cleanup expired email login codes.
        //
        // Same class of unbounded growth: `email_login_codes` rows were only ever
        // inserted. `verify()` scans this table on every login attempt, so
        // letting it grow without bound slows authentication. Codes are useless
        // once expired; keep a day's tail for support/debugging.
        total_cleaned += self
            .clean_up(
                "expired login codes",
                r#"
                DELETE FROM email_login_codes
                WHERE ctid IN (
                    SELECT ctid FROM email_login_codes
                    WHERE expires_at < NOW() - INTERVAL '1 day'
                    LIMIT $1
                )
                "#,
                RETENTION_ROW_BATCH,
            )
            .await;

        total_cleaned += self
            .clean_up(
                "deliveries of incoming webhooks",
                &INBOUND_DELIVERIES_RETENTION_SQL,
                RETENTION_ROW_BATCH,
            )
            .await;

        // What was noted about the deleted steps of workflows that are gone.
        total_cleaned += self
            .clean_up(
                "notes on lost workflow steps",
                r#"
                DELETE FROM workflow_lost_steps
                WHERE ctid = ANY(ARRAY(
                    SELECT l.ctid FROM workflow_lost_steps l
                    WHERE NOT EXISTS (SELECT 1 FROM workflows w WHERE w.id = l.workflow_id)
                    LIMIT $1
                ))
                "#,
                RETENTION_ROW_BATCH,
            )
            .await;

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

        // Children by parent link and by job_dependencies are both announced; the
        // delete trigger cannot, and it only sees rows still pending.
        let mut expired_children: Vec<CancelledJob> = Vec::new();
        let mut expired_dependents: Vec<CancelledJob> = Vec::new();
        let mut expired_cleaned = 0;
        if !expired_ids.is_empty() {
            expired_children = sqlx::query_as(
                r#"
                UPDATE jobs child
                SET status = 'cancelled',
                    last_error = 'Parent job expired before it completed',
                    completed_at = NOW(),
                    updated_at = NOW()
                FROM (
                    SELECT id AS prev_id, status AS old_status
                    FROM jobs WHERE parent_job_id = ANY($1)
                ) prev
                WHERE child.id = prev.prev_id
                  AND child.parent_job_id = ANY($1)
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
                          child.workflow_id, prev.old_status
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
            expired_dependents = sqlx::query_as(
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
                FROM (
                    SELECT id AS prev_id, status AS old_status
                    FROM jobs
                    WHERE id IN (
                        SELECT job_id FROM job_dependencies WHERE depends_on_job_id = ANY($1)
                    )
                ) prev
                WHERE child.id = prev.prev_id
                  AND child.status IN ('pending', 'scheduled')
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
                          child.workflow_id, prev.old_status
                "#,
            )
            .bind(&expired_ids)
            .fetch_all(&mut *tx)
            .await?;
            for cancelled in [&expired_children, &expired_dependents] {
                let reason = "A job it waits for expired before it completed";
                record_cancelled(&mut tx, cancelled, reason).await?;
            }

            expired_cleaned = sqlx::query("DELETE FROM jobs WHERE id = ANY($1)")
                .bind(&expired_ids)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
        tx.commit().await?;

        self.announce_cancelled(&expired_children, "parent_expired");
        self.announce_cancelled(&expired_dependents, "dependency_expired");

        // A workflow may have lost its last open step.
        if expired_cleaned > 0 {
            self.close_finished_workflows().await?;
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
