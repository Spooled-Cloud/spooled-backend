//! Firing the schedules that are due.

use anyhow::Result;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use sqlx::{Connection, PgConnection};
use tracing::{error, info, warn};

use super::Scheduler;
use crate::announce::{JobSource, NewJob};
use crate::api::middleware::limits::{
    check_active_jobs_added, check_new_queue_limit_generic_conn, check_plan_payload, lock_resource,
    queue_name_exists, try_increment_daily_jobs, LimitCheckError,
};
use crate::config::PlanLimits;
use crate::models::{is_claimable_queue_name, CronSchedule};

/// Schedules looked up at a time. The order is made again for every batch, so
/// one that becomes due meanwhile does not wait behind thousands of others.
const DUE_BATCH: i64 = 100;

/// Schedules fired side by side. Each needs one database connection.
const PARALLEL_FIRES: usize = 4;

/// The next `$1` schedules to fire, without those in `$2`: the first due one of
/// every organization, then the second ones, each round in the order they are
/// due. An organization with a thousand schedules in the same minute used to
/// take all the places of a pass, and the schedules of others never fired.
///
/// A retired organization (plan_tier 'deleted') has no key that could claim
/// what its schedules enqueue.
const DUE_SCHEDULES_SQL: &str = r#"
    SELECT id
    FROM (
        SELECT s.id, s.next_run_at,
               ROW_NUMBER() OVER (
                   PARTITION BY s.organization_id ORDER BY s.next_run_at, s.id
               ) AS turn
        FROM schedules s
        JOIN organizations o ON o.id = s.organization_id
        WHERE s.is_active = TRUE
          AND s.next_run_at <= NOW()
          AND o.plan_tier <> 'deleted'
          AND s.id <> ALL($2::TEXT[])
    ) due
    ORDER BY turn, next_run_at, id
    LIMIT $1
"#;

#[derive(sqlx::FromRow)]
struct DueSchedule {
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
    next_run_at: Option<DateTime<Utc>>,
    plan_tier: String,
    custom_limits: Option<serde_json::Value>,
}

/// What became of a schedule that was due.
enum Fire {
    Enqueued,
    /// A limit or a value forbids the job. The run is recorded as failed, and the
    /// schedule waits for its next time.
    Refused,
    /// Another server has it, or it is not due any more.
    Taken,
}

/// Why a due schedule gave no job.
enum NoJob {
    /// The reason for `schedule_runs`.
    Refused(String),
    /// It could not be tried. The schedule stays due.
    Failed(anyhow::Error),
}

impl From<sqlx::Error> for NoJob {
    fn from(e: sqlx::Error) -> Self {
        NoJob::Failed(e.into())
    }
}

impl From<LimitCheckError> for NoJob {
    fn from(e: LimitCheckError) -> Self {
        match e {
            LimitCheckError::Database(_) | LimitCheckError::Busy | LimitCheckError::Conflict(_) => {
                NoJob::Failed(e.into())
            }
            refusal => NoJob::Refused(refusal.to_string()),
        }
    }
}

impl Scheduler {
    /// Fire every schedule that is due.
    pub async fn process_cron_schedules(&self) -> Result<()> {
        let mut enqueued = 0;
        // Those that stay due in this pass, or it would never end.
        let mut put_off: Vec<String> = Vec::new();
        loop {
            let due: Vec<String> = sqlx::query_scalar(DUE_SCHEDULES_SQL)
                .bind(DUE_BATCH)
                .bind(&put_off)
                .fetch_all(&*self.db)
                .await?;
            if due.is_empty() {
                break;
            }
            let mut fires = futures::stream::iter(due)
                .map(|id| async move { (self.fire(&id).await, id) })
                .buffer_unordered(PARALLEL_FIRES);
            while let Some((fire, id)) = fires.next().await {
                match fire {
                    Ok(Fire::Enqueued) => enqueued += 1,
                    Ok(Fire::Refused) => {}
                    Ok(Fire::Taken) => put_off.push(id),
                    // One that fails must not hold up the others.
                    Err(e) => {
                        error!(schedule_id = %id, error = %e, "Failed to fire a schedule; it stays due");
                        put_off.push(id);
                    }
                }
            }
        }
        if enqueued > 0 {
            info!(count = enqueued, "Processed cron schedules");
        }
        Ok(())
    }

    /// Fire one schedule. Everything happens in one transaction that holds the
    /// schedule: the job, its place in the plan's limits, the run and the next
    /// time, or the refusal. Nobody can change the schedule in between, no other
    /// server fires it a second time, and a failure leaves nothing to give back.
    async fn fire(&self, id: &str) -> Result<Fire> {
        let mut tx = self.db.begin().await?;
        let schedule: Option<DueSchedule> = sqlx::query_as(
            r#"
            SELECT s.id, s.organization_id, s.cron_expression, s.timezone, s.queue_name,
                   s.payload_template, s.priority, s.max_retries, s.timeout_seconds, s.tags,
                   s.next_run_at, o.plan_tier, o.custom_limits
            FROM schedules s
            JOIN organizations o ON o.id = s.organization_id
            WHERE s.id = $1
              AND s.is_active = TRUE
              AND s.next_run_at <= NOW()
              AND o.plan_tier <> 'deleted'
            FOR UPDATE OF s SKIP LOCKED
            "#,
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(schedule) = schedule else {
            return Ok(Fire::Taken);
        };

        let job_id = uuid::Uuid::new_v4().to_string();
        let mut attempt = tx.begin().await?;
        let refusal = match enqueue(&mut attempt, &schedule, &job_id).await {
            Ok(()) => {
                attempt.commit().await?;
                None
            }
            Err(NoJob::Refused(reason)) => {
                attempt.rollback().await?;
                Some(reason)
            }
            Err(NoJob::Failed(e)) => return Err(e),
        };

        // The clock now, not at the start of the transaction: a slow insert can
        // outlast the next slot, and a stored time that is already due would fire
        // the same occurrence again.
        let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        let cron = CronSchedule::parse(&schedule.cron_expression).ok();
        log_missed(&schedule, cron.as_ref(), now);
        let next_run = super::next_run_after_occurrence(
            cron.as_ref(),
            &schedule.timezone,
            schedule.next_run_at,
            now,
        );
        sqlx::query(
            r#"
            INSERT INTO schedule_runs
                (id, schedule_id, job_id, status, error_message, started_at, completed_at)
            VALUES (gen_random_uuid()::TEXT, $1, $2, $3, $4, $5, $5)
            "#,
        )
        .bind(&schedule.id)
        .bind(refusal.is_none().then_some(&job_id))
        .bind(if refusal.is_none() {
            "completed"
        } else {
            "failed"
        })
        .bind(&refusal)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            UPDATE schedules
            SET next_run_at = $2,
                last_run_at = CASE WHEN $3 THEN $4 ELSE last_run_at END,
                run_count = run_count + CASE WHEN $3 THEN 1 ELSE 0 END,
                updated_at = NOW()
            WHERE id = $1
            "#,
        )
        .bind(&schedule.id)
        .bind(next_run)
        .bind(refusal.is_none())
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        if let Some(reason) = refusal {
            info!(
                schedule_id = %schedule.id,
                org_id = %schedule.organization_id,
                reason = %reason,
                "A due schedule was refused"
            );
            return Ok(Fire::Refused);
        }
        self.metrics.jobs_enqueued.inc();
        self.announce.webhooks().spawn_dispatch(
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
        self.announce.job_created(
            &schedule.organization_id,
            NewJob {
                id: &job_id,
                queue_name: &schedule.queue_name,
                priority: schedule.priority,
                status: "pending",
            },
            JobSource::Cron(&schedule.id),
        );
        Ok(Fire::Enqueued)
    }
}

/// Insert the schedule's job if the plan allows it, by the rules of `POST /jobs`.
async fn enqueue(
    conn: &mut PgConnection,
    schedule: &DueSchedule,
    job_id: &str,
) -> Result<(), NoJob> {
    let org_id = &schedule.organization_id;
    // Stored before queue names had rules: no claim would ever take the job.
    if !is_claimable_queue_name(&schedule.queue_name) {
        return Err(NoJob::Refused(
            "queue name is not claimable: use 1-100 letters, digits, '-', '_' or '.'".to_string(),
        ));
    }
    let limits =
        PlanLimits::for_tier_with_overrides(&schedule.plan_tier, schedule.custom_limits.as_ref());
    let payload = serde_json::to_string(&schedule.payload_template).unwrap_or_default();
    check_plan_payload(&limits, payload.len())?;

    // An active schedule counts as its queue, so the usual fire takes no lock.
    // One that does not must not pass the limit beside a first `POST /jobs`.
    if !queue_name_exists(&mut *conn, org_id, &schedule.queue_name).await? {
        lock_resource(&mut *conn, org_id, "queues").await?;
        if !queue_name_exists(&mut *conn, org_id, &schedule.queue_name).await? {
            check_new_queue_limit_generic_conn(&mut *conn, org_id, 1).await?;
        }
    }

    sqlx::query(
        r#"
        INSERT INTO jobs (
            id, organization_id, queue_name, status, payload,
            priority, max_retries, timeout_seconds, tags, created_at, updated_at
        )
        VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, $8, $9, $9)
        "#,
    )
    .bind(job_id)
    .bind(org_id)
    .bind(&schedule.queue_name)
    .bind(&schedule.payload_template)
    .bind(schedule.priority)
    .bind(schedule.max_retries)
    .bind(schedule.timeout_seconds)
    .bind(&schedule.tags)
    .bind(Utc::now())
    .execute(&mut *conn)
    .await
    .map_err(|e| match e.as_database_error() {
        // A value of the schedule that a job may not have. It will not get better.
        Some(db)
            if db
                .code()
                .is_some_and(|code| code.starts_with("22") || code == "23514") =>
        {
            NoJob::Refused(format!("the job was rejected: {}", db.message()))
        }
        _ => e.into(),
    })?;

    check_active_jobs_added(&mut *conn, org_id, 1).await?;
    // Last, as it locks the counter that every enqueue of the organization needs.
    let daily_limit = limits.max_jobs_per_day.map_or(-1, |max| max as i64);
    let mut counter = conn.begin().await?;
    match try_increment_daily_jobs(&mut *counter, org_id, 1, daily_limit).await {
        Ok(count) if count >= 0 => counter.commit().await?,
        Ok(_) => {
            return Err(NoJob::Refused(format!(
                "jobs per day limit reached (limit {daily_limit})"
            )));
        }
        // A counter that does not work must not stop every schedule there is.
        Err(e) => {
            counter.rollback().await?;
            warn!(error = %e, org_id = %org_id, "Could not count a scheduled job; it is not counted");
        }
    }
    Ok(())
}

/// Times that passed while no server was there are skipped: the schedule runs
/// once now, and then at its next time. Making up for them would enqueue any
/// number of late jobs at once.
fn log_missed(schedule: &DueSchedule, cron: Option<&CronSchedule>, now: DateTime<Utc>) {
    let (Some(cron), Some(due)) = (cron, schedule.next_run_at) else {
        return;
    };
    let mut missed = 0u32;
    let mut at = due;
    while let Some(next) = cron.next_run_after_in_timezone(at, &schedule.timezone) {
        if next >= now || missed >= 100 {
            break;
        }
        missed += 1;
        at = next;
    }
    if missed > 0 {
        warn!(
            schedule_id = %schedule.id,
            org_id = %schedule.organization_id,
            missed,
            due_since = %due,
            "Skipped the times at which no server fired this schedule"
        );
    }
}
