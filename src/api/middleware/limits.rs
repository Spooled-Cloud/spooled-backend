//! Plan limits checking middleware and utilities
//!
//! Provides functions to check and enforce plan-based resource limits.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use sqlx::PgPool;

use crate::config::{LimitError, PlanLimits};

/// Response returned when a plan limit is exceeded
#[derive(Debug, Serialize)]
pub struct LimitExceededResponse {
    pub error: String,
    /// Stable machine-readable code so SDKs classify this correctly (previously
    /// the body had no `code`, so clients fell back to "UNKNOWN_ERROR").
    pub code: String,
    pub message: String,
    pub resource: String,
    pub current: u64,
    pub limit: u64,
    pub plan: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_to: Option<String>,
}

impl From<LimitError> for LimitExceededResponse {
    fn from(err: LimitError) -> Self {
        Self {
            error: "limit_exceeded".to_string(),
            code: "QUOTA_EXCEEDED".to_string(),
            message: err.to_string(),
            resource: err.resource,
            current: err.current,
            limit: err.limit,
            plan: err.plan,
            upgrade_to: err.upgrade_to,
        }
    }
}

impl IntoResponse for LimitExceededResponse {
    fn into_response(self) -> Response {
        // 429 (not 403): exceeding a plan quota/limit is a "too many" condition,
        // matching the concurrency-race path that already returned 429.
        (StatusCode::TOO_MANY_REQUESTS, Json(self)).into_response()
    }
}

/// Response returned when a feature is disabled on the current plan
#[derive(Debug, Serialize)]
pub struct FeatureDisabledResponse {
    pub error: String,
    pub message: String,
    pub feature: String,
    pub plan: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_to: Option<String>,
}

impl IntoResponse for FeatureDisabledResponse {
    fn into_response(self) -> Response {
        (StatusCode::FORBIDDEN, Json(self)).into_response()
    }
}

/// Organization resource counts from database
#[derive(Debug, Default)]
pub struct ResourceCounts {
    pub active_jobs: u64,
    pub queues: u64,
    pub workers: u64,
    pub api_keys: u64,
    pub schedules: u64,
    pub workflows: u64,
    pub webhooks: u64,
    pub jobs_today: u64,
}

/// Get current resource counts for an organization
pub async fn get_resource_counts(
    pool: &PgPool,
    org_id: &str,
) -> Result<ResourceCounts, sqlx::Error> {
    let row: (i64, i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT active_jobs, queues, workers, api_keys, schedules, workflows, webhooks, jobs_today \
         FROM get_org_resource_counts($1)",
    )
        .bind(org_id)
        .fetch_one(pool)
        .await?;

    Ok(ResourceCounts {
        active_jobs: row.0 as u64,
        queues: row.1 as u64,
        workers: row.2 as u64,
        api_keys: row.3 as u64,
        schedules: row.4 as u64,
        workflows: row.5 as u64,
        webhooks: row.6 as u64,
        jobs_today: row.7 as u64,
    })
}

/// Get the plan tier for an organization
pub async fn get_org_plan_tier(pool: &PgPool, org_id: &str) -> Result<String, sqlx::Error> {
    let row: (String,) = sqlx::query_as("SELECT plan_tier FROM organizations WHERE id = $1")
        .bind(org_id)
        .fetch_one(pool)
        .await?;

    Ok(row.0)
}

/// Get the plan tier and custom limits for an organization
pub async fn get_org_plan_and_limits(
    pool: &PgPool,
    org_id: &str,
) -> Result<(String, Option<serde_json::Value>), sqlx::Error> {
    let row: (String, Option<serde_json::Value>) =
        sqlx::query_as("SELECT plan_tier, custom_limits FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(pool)
            .await?;

    Ok(row)
}

/// Check if creating a resource would exceed limits
///
/// Returns Ok(()) if allowed, Err with response if limit exceeded
pub async fn check_resource_limit(
    pool: &PgPool,
    org_id: &str,
    resource: &str,
    adding: u64,
) -> Result<(), Response> {
    let (plan_tier, custom_limits) = get_org_plan_and_limits(pool, org_id).await.map_err(|e| {
        tracing::error!(error = %e, "Failed to get org plan tier");
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    })?;

    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());

    // Check if feature is disabled
    if limits.is_disabled(resource) {
        return Err(FeatureDisabledResponse {
            error: "feature_disabled".to_string(),
            message: format!(
                "{} is not available on the {} plan. Upgrade to unlock this feature.",
                resource, limits.display_name
            ),
            feature: resource.to_string(),
            plan: limits.tier.clone(),
            upgrade_to: Some("starter".to_string()),
        }
        .into_response());
    }

    let current = count_resource(pool, org_id, resource).await.map_err(|e| {
        tracing::error!(error = %e, "Failed to get resource counts");
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    })?;
    let Some(current) = current else {
        return Ok(()); // Unknown resource, allow
    };

    limits
        .check_limit(resource, current, adding)
        .map_err(|e| LimitExceededResponse::from(e).into_response())
}

/// Acquire a per-`(org, resource)` transaction-scoped advisory lock so that
/// concurrent creators of the same resource for the same org serialize. The lock
/// releases automatically when the transaction commits/rolls back. Must be held
/// across [`check_resource_limit_conn`] AND the caller's INSERT so the cap is
/// enforced atomically (otherwise concurrent creates each read count < limit).
pub async fn lock_resource(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    resource: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(resource_lock_name(org_id, resource))
        .execute(conn)
        .await?;
    Ok(())
}

fn resource_lock_name(org_id: &str, resource: &str) -> String {
    format!("res_limit:{org_id}:{resource}")
}

/// Same as [`check_resource_limit`] but runs the plan + count reads on a
/// caller-provided connection, so the check and the caller's INSERT can share
/// one transaction guarded by [`lock_resource`]. This is what makes the resource
/// cap exact under concurrency.
pub async fn check_resource_limit_conn(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    resource: &str,
    adding: u64,
) -> Result<(), Response> {
    let limits = plan_limits_conn(&mut *conn, org_id).await?;

    if limits.is_disabled(resource) {
        return Err(FeatureDisabledResponse {
            error: "feature_disabled".to_string(),
            message: format!(
                "{} is not available on the {} plan. Upgrade to unlock this feature.",
                resource, limits.display_name
            ),
            feature: resource.to_string(),
            plan: limits.tier.clone(),
            upgrade_to: Some("starter".to_string()),
        }
        .into_response());
    }

    let Some(current) = resource_count_conn(&mut *conn, org_id, resource).await? else {
        return Ok(()); // Unknown resource, allow
    };

    limits
        .check_limit(resource, current, adding)
        .map_err(|e| LimitExceededResponse::from(e).into_response())
}

/// How many more of `resource` fit under the org's plan right now: `None`
/// when it is unlimited, `Some(0)` when it is disabled or at its cap. Reads on
/// `conn` like [`check_resource_limit_conn`], so a caller holding
/// [`lock_resource`] gets an answer that stays true until it commits.
pub async fn resource_room_conn(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    resource: &str,
) -> Result<Option<u64>, Response> {
    let limits = plan_limits_conn(&mut *conn, org_id).await?;
    if limits.is_disabled(resource) {
        return Ok(Some(0));
    }
    let Some(max) = limits.limit_for(resource) else {
        return Ok(None);
    };
    let current = resource_count_conn(&mut *conn, org_id, resource)
        .await?
        .unwrap_or(0);
    Ok(Some(max.saturating_sub(current)))
}

async fn plan_limits_conn(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
) -> Result<PlanLimits, Response> {
    let (plan_tier, custom_limits): (String, Option<serde_json::Value>) =
        sqlx::query_as("SELECT plan_tier, custom_limits FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "Failed to get org plan tier");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
            })?;
    Ok(PlanLimits::for_tier_with_overrides(
        &plan_tier,
        custom_limits.as_ref(),
    ))
}

/// The org's current count of `resource`, or `None` for an unknown resource.
async fn resource_count_conn(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    resource: &str,
) -> Result<Option<u64>, Response> {
    count_resource(conn, org_id, resource).await.map_err(|e| {
        tracing::error!(error = %e, "Failed to get resource counts");
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    })
}

/// Count one resource, with the definition `get_org_resource_counts` has for it.
/// That function counts all of them, the active jobs included, which takes as
/// long as the backlog is.
async fn count_resource<'e, E>(
    executor: E,
    org_id: &str,
    resource: &str,
) -> Result<Option<u64>, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    let sql = match resource {
        "jobs_per_day" => "SELECT COALESCE(get_daily_jobs($1), 0)",
        "active_jobs" => {
            "SELECT COUNT(*) FROM jobs \
             WHERE organization_id = $1 AND status IN ('pending', 'processing', 'scheduled')"
        }
        "queues" => "SELECT get_org_queue_count($1)",
        "workers" => {
            "SELECT COUNT(*) FROM workers w \
             WHERE w.organization_id = $1 AND worker_counts_toward_cap(w.status, w.last_heartbeat)"
        }
        "api_keys" => {
            "SELECT COUNT(*) FROM api_keys \
             WHERE organization_id = $1 AND is_active = TRUE AND is_system = FALSE \
               AND (expires_at IS NULL OR expires_at > NOW())"
        }
        "schedules" => {
            "SELECT COUNT(*) FROM schedules WHERE organization_id = $1 AND is_active = TRUE"
        }
        "workflows" => {
            "SELECT COUNT(*) FROM workflows \
             WHERE organization_id = $1 AND status IN ('pending', 'running')"
        }
        "webhooks" => {
            "SELECT COUNT(*) FROM outgoing_webhooks WHERE organization_id = $1 AND enabled = TRUE"
        }
        _ => return Ok(None),
    };
    let count: i64 = sqlx::query_scalar(sql)
        .bind(org_id)
        .fetch_one(executor)
        .await?;
    Ok(Some(count as u64))
}

/// How many active jobs are counted for a limit of `max`: a little past it. The
/// refusal names the number, and an org that has outgrown its plan by a hundred
/// thousand jobs must not pay for counting them on every enqueue.
///
/// The counting statements ask for the order of `idx_jobs_active`. Without it
/// the planner may collect all matching rows in a bitmap before it stops.
fn active_jobs_counted(max: u64) -> i64 {
    i64::try_from(max.saturating_add(1_000)).unwrap_or(i64::MAX)
}

/// How long a transaction waits for the lock of the active-jobs limit. Waiting
/// takes a database connection, which every organization shares.
const ACTIVE_JOBS_LOCK_WAIT: &str = "3s";

/// `Retry-After` of a request that waited that long.
pub const BUSY_RETRY_AFTER_SECS: u64 = 1;

/// Error type for limit check failures (usable by HTTP, gRPC, etc.)
#[derive(Debug)]
pub enum LimitCheckError {
    /// Database error during limit check
    Database(String),
    /// Postgres rolled the transaction back because of a concurrent one (see
    /// [`crate::db::is_conflict`]): it can run again.
    Conflict(sqlx::Error),
    /// Job limit exceeded
    LimitExceeded(crate::config::LimitError),
    /// Too many requests of the org wait for the lock of a limit. Nothing was
    /// changed, and the same request can be sent again.
    Busy,
    /// Payload too large for current plan
    PayloadTooLarge {
        current: u64,
        limit: u64,
        plan: String,
        upgrade_to: Option<String>,
    },
}

impl std::fmt::Display for LimitCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LimitCheckError::Database(msg) => write!(f, "Database error: {}", msg),
            LimitCheckError::LimitExceeded(err) => write!(f, "{}", err),
            LimitCheckError::Busy | LimitCheckError::Conflict(_) => write!(
                f,
                "Too many requests, please retry after {BUSY_RETRY_AFTER_SECS} seconds"
            ),
            LimitCheckError::PayloadTooLarge {
                current,
                limit,
                plan,
                upgrade_to,
            } => {
                write!(
                    f,
                    "payload size limit reached ({}/{}) on plan {}",
                    current, limit, plan
                )?;
                if let Some(upgrade) = upgrade_to {
                    write!(f, ". Upgrade to {} for higher limits.", upgrade)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for LimitCheckError {}

/// Check job creation limits (both daily and active) - generic version
/// Returns LimitCheckError which can be converted to HTTP Response or gRPC Status
pub async fn check_job_limits_generic(
    pool: &PgPool,
    org_id: &str,
    job_count: u64,
) -> Result<(), LimitCheckError> {
    let (plan_tier, custom_limits) = get_org_plan_and_limits(pool, org_id)
        .await
        .map_err(|e| LimitCheckError::Database(e.to_string()))?;

    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());
    let max_active = limits.limit_for("active_jobs");
    if max_active.is_none() && limits.limit_for("jobs_per_day").is_none() {
        return Ok(());
    }
    // LIMIT 0 where the plan has no such limit.
    let (today, active): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(get_daily_jobs($1), 0), \
                (SELECT COUNT(*) FROM ( \
                     SELECT 1 FROM jobs WHERE organization_id = $1 \
                       AND status IN ('pending', 'processing', 'scheduled') \
                     ORDER BY queue_name, status LIMIT $2 \
                 ) AS counted)",
    )
    .bind(org_id)
    .bind(max_active.map_or(0, active_jobs_counted))
    .fetch_one(pool)
    .await
    .map_err(|e| LimitCheckError::Database(e.to_string()))?;

    // Check daily limit
    limits
        .check_limit("jobs_per_day", today as u64, job_count)
        .map_err(LimitCheckError::LimitExceeded)?;

    // Check active jobs limit
    limits
        .check_limit("active_jobs", active as u64, job_count)
        .map_err(LimitCheckError::LimitExceeded)?;

    Ok(())
}

/// The org's active jobs against `max_active_jobs`, counted under the cap's
/// lock: the answer stays true until the transaction ends.
pub struct ActiveJobs {
    limits: PlanLimits,
    count: u64,
}

impl ActiveJobs {
    /// How many more jobs fit.
    pub fn room(&self) -> u64 {
        self.limits
            .limit_for("active_jobs")
            .map_or(u64::MAX, |max| max.saturating_sub(self.count))
    }

    /// The refusal for `adding` jobs on top of the counted ones, if they do not fit.
    pub fn check(&self, adding: u64) -> Result<(), LimitCheckError> {
        self.limits
            .check_limit("active_jobs", self.count, adding)
            .map_err(LimitCheckError::LimitExceeded)
    }
}

/// Take the `active_jobs` lock and count. `None`, without a lock, on a plan that
/// does not limit them. [`LimitCheckError::Busy`] when the lock is not free in
/// time: whatever holds it for so long, the requests that wait for it must not
/// fill the connection pool.
///
/// Lock order: `workflows`, `queues`, rows, and this one last. Only a retry from
/// the dead-letter queue takes rows after it, and every retry holds `workflows`.
pub async fn lock_active_jobs(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
) -> Result<Option<ActiveJobs>, LimitCheckError> {
    let database = |e: sqlx::Error| match crate::db::is_conflict(&e) {
        true => LimitCheckError::Conflict(e),
        false => LimitCheckError::Database(e.to_string()),
    };
    let (plan_tier, custom_limits): (String, Option<serde_json::Value>) =
        sqlx::query_as("SELECT plan_tier, custom_limits FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(&mut *conn)
            .await
            .map_err(database)?;
    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());
    let Some(max) = limits.limit_for("active_jobs") else {
        return Ok(None);
    };
    // The time limit is for this lock alone: it comes with the statement that
    // takes the lock (a select list runs from left to right), and the count puts
    // the former one back. Neither needs a round trip of its own.
    let (former_timeout, _, _): (String, String, String) = sqlx::query_as(
        "SELECT current_setting('lock_timeout'), set_config('lock_timeout', $2, TRUE), \
                pg_advisory_xact_lock(hashtext($1))::TEXT",
    )
    .bind(resource_lock_name(org_id, "active_jobs"))
    .bind(ACTIVE_JOBS_LOCK_WAIT)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| {
        // 55P03, lock_not_available.
        let busy = e
            .as_database_error()
            .and_then(|db| db.code())
            .is_some_and(|code| code == "55P03");
        if busy {
            tracing::warn!(org_id = %org_id, "The active-jobs lock was not free in time");
            LimitCheckError::Busy
        } else {
            database(e)
        }
    })?;
    let (count, _): (i64, String) = sqlx::query_as(
        "SELECT COUNT(*), set_config('lock_timeout', $3, TRUE) FROM ( \
             SELECT 1 FROM jobs \
             WHERE organization_id = $1 AND status IN ('pending', 'processing', 'scheduled') \
             ORDER BY queue_name, status LIMIT $2 \
         ) AS counted",
    )
    .bind(org_id)
    .bind(active_jobs_counted(max))
    .bind(former_timeout)
    .fetch_one(&mut *conn)
    .await
    .map_err(database)?;
    Ok(Some(ActiveJobs {
        limits,
        count: count as u64,
    }))
}

/// Enforce `max_active_jobs` in a transaction that has just put `added` jobs
/// into the queue. Call it last: an error means that the caller rolls back.
///
/// The checks before the transaction read the count without a lock, so parallel
/// requests all saw the last free place. Counting what is there, after the
/// change, also covers what a retry brings back with a job.
pub async fn check_active_jobs_added(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    added: u64,
) -> Result<(), LimitCheckError> {
    if added == 0 {
        return Ok(());
    }
    match lock_active_jobs(conn, org_id).await? {
        Some(active) => ActiveJobs {
            count: active.count.saturating_sub(added),
            ..active
        }
        .check(added),
        None => Ok(()),
    }
}

/// The HTTP answer for a failed limit check.
pub fn limit_response(e: LimitCheckError) -> Response {
    match e {
        LimitCheckError::LimitExceeded(err) => LimitExceededResponse::from(err).into_response(),
        LimitCheckError::Busy | LimitCheckError::Conflict(_) => {
            crate::error::AppError::RateLimitExceededWithRetry(BUSY_RETRY_AFTER_SECS)
                .into_response()
        }
        other => {
            tracing::error!(error = %other, "Failed during limit check");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
        }
    }
}

/// What a queue contributes to a job that is about to be enqueued into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueJobDefaults {
    /// `queue_config.max_retries`, or the server default for unconfigured queues.
    pub max_retries: i32,
    /// `queue_config.default_timeout`, or the server default.
    pub timeout_seconds: i32,
    /// Whether the queue already exists for the org: it has a `queue_config` row,
    /// holds jobs, or is the target of an active schedule. A job into a queue
    /// that does not exist yet creates it, which counts against `max_queues`.
    pub exists: bool,
}

/// Read a queue's job defaults and whether it already exists, in one query.
///
/// Jobs that omit `max_retries` / `timeout_seconds` take them from here, so
/// `PUT /queues/{name}/config` actually changes new jobs (it used to be ignored
/// in favour of the server-wide defaults).
pub async fn queue_job_defaults(
    pool: &PgPool,
    settings: &crate::config::QueueSettings,
    org_id: &str,
    queue_name: &str,
) -> Result<QueueJobDefaults, sqlx::Error> {
    let (max_retries, timeout, exists): (Option<i32>, Option<i32>, bool) = sqlx::query_as(
        r#"
        SELECT qc.max_retries,
               qc.default_timeout,
               (qc.queue_name IS NOT NULL
                OR EXISTS (SELECT 1 FROM jobs
                           WHERE organization_id = $1 AND queue_name = $2)
                OR EXISTS (SELECT 1 FROM schedules
                           WHERE organization_id = $1 AND queue_name = $2 AND is_active = TRUE))
        FROM (SELECT 1) AS one
        LEFT JOIN queue_config qc
               ON qc.organization_id = $1 AND qc.queue_name = $2
        "#,
    )
    .bind(org_id)
    .bind(queue_name)
    .fetch_one(pool)
    .await?;

    Ok(QueueJobDefaults {
        max_retries: max_retries.unwrap_or(settings.default_max_retries),
        timeout_seconds: timeout.unwrap_or(settings.default_timeout_secs),
        exists,
    })
}

/// Enforce the plan's `max_queues` for a job that would create a new queue.
///
/// Queues are implicit — the first job into a name creates it — so the cap has to
/// be checked on enqueue, not only on `PUT /queues/{name}/config`. Callers check
/// [`QueueJobDefaults::exists`] first, so jobs into existing queues never pay for
/// this and an org already over its cap keeps working in the queues it has.
pub async fn check_new_queue_limit_generic(
    pool: &PgPool,
    org_id: &str,
    new_queues: u64,
) -> Result<(), LimitCheckError> {
    if new_queues == 0 {
        return Ok(());
    }
    let (plan_tier, custom_limits) = get_org_plan_and_limits(pool, org_id)
        .await
        .map_err(|e| LimitCheckError::Database(e.to_string()))?;
    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());
    if limits.max_queues.is_none() {
        return Ok(());
    }
    let queues = count_resource(pool, org_id, "queues")
        .await
        .map_err(|e| LimitCheckError::Database(e.to_string()))?
        .unwrap_or(0);
    limits
        .check_limit("queues", queues, new_queues)
        .map_err(LimitCheckError::LimitExceeded)
}

/// HTTP wrapper around [`check_new_queue_limit_generic`].
pub async fn check_new_queue_limit(
    pool: &PgPool,
    org_id: &str,
    new_queues: u64,
) -> Result<(), Response> {
    check_new_queue_limit_generic(pool, org_id, new_queues)
        .await
        .map_err(|e| match e {
            LimitCheckError::LimitExceeded(err) => LimitExceededResponse::from(err).into_response(),
            other => {
                tracing::error!(error = %other, "Failed during queue limit check");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
            }
        })
}

/// Whether `queue_name` already counts toward `max_queues` for this org.
///
/// Same definition as [`queue_job_defaults`]'s `exists` flag, on the caller's
/// connection so it can run under [`lock_resource`].
pub async fn queue_name_exists(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    queue_name: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT (
            EXISTS (
                SELECT 1 FROM queue_config
                WHERE organization_id = $1 AND queue_name = $2
            )
            OR EXISTS (
                SELECT 1 FROM jobs
                WHERE organization_id = $1 AND queue_name = $2
            )
            OR EXISTS (
                SELECT 1 FROM schedules
                WHERE organization_id = $1 AND queue_name = $2 AND is_active = TRUE
            )
        )
        "#,
    )
    .bind(org_id)
    .bind(queue_name)
    .fetch_one(&mut *conn)
    .await
}

/// Same as [`check_new_queue_limit_generic`] on a caller-provided connection.
///
/// Required wherever the caller already holds a transaction (and possibly an
/// advisory lock): taking a second pool connection there deadlocks the pool
/// once pool-size callers are waiting on the lock. gRPC maps
/// [`LimitCheckError`] itself; HTTP uses [`check_new_queue_limit_conn`].
pub async fn check_new_queue_limit_generic_conn(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    new_queues: u64,
) -> Result<(), LimitCheckError> {
    if new_queues == 0 {
        return Ok(());
    }
    let (plan_tier, custom_limits): (String, Option<serde_json::Value>) =
        sqlx::query_as("SELECT plan_tier, custom_limits FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| LimitCheckError::Database(e.to_string()))?;
    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());
    if limits.max_queues.is_none() {
        return Ok(());
    }
    let queues = count_resource(&mut *conn, org_id, "queues")
        .await
        .map_err(|e| LimitCheckError::Database(e.to_string()))?
        .unwrap_or(0);
    limits
        .check_limit("queues", queues, new_queues)
        .map_err(LimitCheckError::LimitExceeded)
}

/// HTTP wrapper around [`check_new_queue_limit_generic_conn`].
pub async fn check_new_queue_limit_conn(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    new_queues: u64,
) -> Result<(), Response> {
    check_new_queue_limit_generic_conn(conn, org_id, new_queues)
        .await
        .map_err(|e| match e {
            LimitCheckError::LimitExceeded(err) => LimitExceededResponse::from(err).into_response(),
            other => {
                tracing::error!(error = %other, "Failed during queue limit check");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
            }
        })
}

/// Check payload size against plan limits - generic version (usable by HTTP, gRPC, etc.)
pub async fn check_payload_size_generic(
    pool: &PgPool,
    org_id: &str,
    payload_size: usize,
) -> Result<(), LimitCheckError> {
    let (plan_tier, custom_limits) = get_org_plan_and_limits(pool, org_id)
        .await
        .map_err(|e| LimitCheckError::Database(e.to_string()))?;

    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());
    check_plan_payload(&limits, payload_size)
}

/// Whether a payload of this many bytes fits under a plan.
pub fn check_plan_payload(limits: &PlanLimits, payload_size: usize) -> Result<(), LimitCheckError> {
    if payload_size > limits.max_payload_size_bytes {
        let upgrade_to = match limits.tier.as_str() {
            "free" => Some("starter".to_string()),
            "starter" => Some("pro".to_string()),
            "pro" => Some("enterprise".to_string()),
            _ => None,
        };

        return Err(LimitCheckError::PayloadTooLarge {
            current: payload_size as u64,
            limit: limits.max_payload_size_bytes as u64,
            plan: limits.tier.clone(),
            upgrade_to,
        });
    }

    Ok(())
}

/// Check job creation limits (both daily and active) - HTTP version
pub async fn check_job_limits(pool: &PgPool, org_id: &str, job_count: u64) -> Result<(), Response> {
    check_job_limits_generic(pool, org_id, job_count)
        .await
        .map_err(limit_response)
}

/// Check payload size against plan limits
pub async fn check_payload_size(
    pool: &PgPool,
    org_id: &str,
    payload_size: usize,
) -> Result<(), Response> {
    check_payload_size_generic(pool, org_id, payload_size)
        .await
        .map_err(|e| match e {
            LimitCheckError::Database(msg) => {
                tracing::error!(error = %msg, "Failed to get org plan tier");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
            }
            LimitCheckError::LimitExceeded(_)
            | LimitCheckError::Busy
            | LimitCheckError::Conflict(_) => {
                // Not expected for payload checks; treat as internal mapping error
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
            }
            LimitCheckError::PayloadTooLarge {
                current,
                limit,
                plan,
                upgrade_to,
            } => (
                // Must carry an explicit status: `Json(..).into_response()` defaults to
                // HTTP 200, so clients received an error body under a success status and
                // treated the rejected job as accepted. 413 is the correct status for a
                // payload that exceeds the (plan) size limit.
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(serde_json::json!({
                    "error": "payload_too_large",
                    "code": "PAYLOAD_TOO_LARGE",
                    "message": format!(
                        "Payload size ({} bytes) exceeds plan limit ({} bytes). Upgrade for larger payloads.",
                        current, limit
                    ),
                    "current": current,
                    "limit": limit,
                    "plan": plan,
                    // The plan to move to, as on every quota error (was a bare
                    // `true`); null on the top plan.
                    "upgrade_to": upgrade_to
                })),
            )
                .into_response(),
        })
}

/// Increment daily job counter
///
/// Returns the new count
pub async fn increment_daily_jobs(
    pool: &PgPool,
    org_id: &str,
    count: i32,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as("SELECT increment_daily_jobs($1, $2)")
        .bind(org_id)
        .bind(count)
        .fetch_one(pool)
        .await?;

    Ok(row.0)
}

/// Return unused daily-quota credits reserved by a batch that did not fully
/// materialise (in-batch duplicates, idempotency hits, or a failed insert).
///
/// `count` is POSITIVE. Do **not** call [`increment_daily_jobs`] with a negative
/// value to achieve this: that function assigns rather than adds when the daily
/// reset date has rolled over, so a refund crossing midnight set the day's
/// counter negative and granted free quota. `refund_daily_jobs` floors every
/// counter at zero, takes the credits out of `total_jobs_created` again (they
/// stand for jobs that were never created), and leaves the counter of a new day
/// alone until a job of that day has reset it.
pub async fn refund_daily_jobs(
    pool: &PgPool,
    org_id: &str,
    count: i32,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as("SELECT refund_daily_jobs($1, $2)")
        .bind(org_id)
        .bind(count)
        .fetch_one(pool)
        .await?;

    Ok(row.0)
}

/// The org plan's daily jobs cap as an `i64` (`-1` = unlimited).
pub async fn daily_jobs_limit(pool: &PgPool, org_id: &str) -> Result<i64, sqlx::Error> {
    let (plan_tier, custom_limits) = get_org_plan_and_limits(pool, org_id).await?;
    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());
    Ok(limits.max_jobs_per_day.map(|v| v as i64).unwrap_or(-1))
}

/// Atomically enforce **and** increment the daily job counter.
///
/// Returns the new daily count, or `-1` if the increment would exceed `limit`
/// (`limit < 0` = unlimited). This replaces the previous check-then-increment
/// pattern that let concurrent enqueues overshoot the cap.
pub async fn try_increment_daily_jobs(
    executor: impl sqlx::PgExecutor<'_>,
    org_id: &str,
    count: i32,
    limit: i64,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as("SELECT try_increment_daily_jobs($1, $2, $3)")
        .bind(org_id)
        .bind(count)
        .bind(limit)
        .fetch_one(executor)
        .await?;

    Ok(row.0)
}

/// Get organization usage and limits info for display
#[derive(Debug, Serialize)]
pub struct UsageInfo {
    pub plan: String,
    pub plan_display_name: String,
    pub limits: PlanLimits,
    pub usage: ResourceUsage,
    pub warnings: Vec<UsageWarning>,
}

#[derive(Debug, Serialize)]
pub struct ResourceUsage {
    pub jobs_today: UsageItem,
    pub active_jobs: UsageItem,
    pub queues: UsageItem,
    pub workers: UsageItem,
    pub api_keys: UsageItem,
    pub schedules: UsageItem,
    pub workflows: UsageItem,
    pub webhooks: UsageItem,
}

#[derive(Debug, Serialize)]
pub struct UsageItem {
    pub current: u64,
    pub limit: Option<u64>,
    pub percentage: Option<f64>,
    pub is_disabled: bool,
}

#[derive(Debug, Serialize)]
pub struct UsageWarning {
    pub resource: String,
    pub message: String,
    pub severity: String, // "warning" or "critical"
}

/// Get full usage info for an organization
pub async fn get_usage_info(pool: &PgPool, org_id: &str) -> Result<UsageInfo, sqlx::Error> {
    let (plan_tier, custom_limits) = get_org_plan_and_limits(pool, org_id).await?;
    let limits = PlanLimits::for_tier_with_overrides(&plan_tier, custom_limits.as_ref());
    let counts = get_resource_counts(pool, org_id).await?;

    let warning_threshold = limits.warning_threshold();
    let mut warnings = Vec::new();

    // Helper to create usage item and check for warnings
    let mut make_item = |resource: &str, current: u64, limit: Option<u64>| -> UsageItem {
        let is_disabled = limits.is_disabled(resource);
        // Free workflows are capped at 0 (disabled). 0/0 is NaN and serde_json
        // refuses to serialize it, so GET /organizations/usage 500'd on free.
        let percentage = match limit {
            Some(max) if max > 0 => Some((current as f64 / max as f64) * 100.0),
            _ => None,
        };

        if !is_disabled {
            if let Some(pct) = percentage {
                if pct >= 100.0 {
                    warnings.push(UsageWarning {
                        resource: resource.to_string(),
                        message: format!("{} limit reached", resource.replace('_', " ")),
                        severity: "critical".to_string(),
                    });
                } else if pct >= warning_threshold {
                    warnings.push(UsageWarning {
                        resource: resource.to_string(),
                        message: format!("{} at {:.0}% of limit", resource.replace('_', " "), pct),
                        severity: "warning".to_string(),
                    });
                }
            }
        }

        UsageItem {
            current,
            limit,
            percentage,
            is_disabled,
        }
    };

    let usage = ResourceUsage {
        jobs_today: make_item("jobs_per_day", counts.jobs_today, limits.max_jobs_per_day),
        active_jobs: make_item("active_jobs", counts.active_jobs, limits.max_active_jobs),
        queues: make_item("queues", counts.queues, limits.max_queues.map(|v| v as u64)),
        workers: make_item(
            "workers",
            counts.workers,
            limits.max_workers.map(|v| v as u64),
        ),
        api_keys: make_item(
            "api_keys",
            counts.api_keys,
            limits.max_api_keys.map(|v| v as u64),
        ),
        schedules: make_item(
            "schedules",
            counts.schedules,
            limits.max_schedules.map(|v| v as u64),
        ),
        workflows: make_item(
            "workflows",
            counts.workflows,
            limits.max_workflows.map(|v| v as u64),
        ),
        webhooks: make_item(
            "webhooks",
            counts.webhooks,
            limits.max_webhooks.map(|v| v as u64),
        ),
    };

    Ok(UsageInfo {
        plan: limits.tier.clone(),
        plan_display_name: limits.display_name.clone(),
        limits,
        usage,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LimitError;

    #[test]
    fn test_limit_exceeded_response_from_limit_error() {
        let err = LimitError {
            resource: "active_jobs".to_string(),
            current: 100,
            limit: 50,
            plan: "free".to_string(),
            upgrade_to: Some("starter".to_string()),
        };

        let response: LimitExceededResponse = err.into();
        assert_eq!(response.error, "limit_exceeded");
        assert_eq!(response.resource, "active_jobs");
        assert_eq!(response.current, 100);
        assert_eq!(response.limit, 50);
        assert_eq!(response.plan, "free");
        assert_eq!(response.upgrade_to, Some("starter".to_string()));
    }

    #[test]
    fn test_limit_exceeded_response_serialization() {
        let response = LimitExceededResponse {
            error: "limit_exceeded".to_string(),
            code: "QUOTA_EXCEEDED".to_string(),
            message: "You've reached the limit".to_string(),
            resource: "queues".to_string(),
            current: 10,
            limit: 5,
            plan: "starter".to_string(),
            upgrade_to: Some("pro".to_string()),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("limit_exceeded"));
        assert!(json.contains("queues"));
        assert!(json.contains("\"current\":10"));
        assert!(json.contains("\"limit\":5"));
        assert!(json.contains("pro"));
    }

    #[test]
    fn test_limit_exceeded_response_without_upgrade() {
        let response = LimitExceededResponse {
            error: "limit_exceeded".to_string(),
            code: "QUOTA_EXCEEDED".to_string(),
            message: "Maximum reached".to_string(),
            resource: "workers".to_string(),
            current: 200,
            limit: 100,
            plan: "enterprise".to_string(),
            upgrade_to: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("enterprise"));
        assert!(json.contains("QUOTA_EXCEEDED"));
        // upgrade_to should be skipped
        assert!(!json.contains("upgrade_to"));
    }

    #[test]
    fn test_feature_disabled_response_serialization() {
        let response = FeatureDisabledResponse {
            error: "feature_disabled".to_string(),
            message: "Workflows are not available on free plan".to_string(),
            feature: "workflows".to_string(),
            plan: "free".to_string(),
            upgrade_to: Some("starter".to_string()),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("feature_disabled"));
        assert!(json.contains("workflows"));
        assert!(json.contains("free"));
        assert!(json.contains("starter"));
    }

    #[test]
    fn test_resource_counts_default() {
        let counts = ResourceCounts::default();
        assert_eq!(counts.active_jobs, 0);
        assert_eq!(counts.queues, 0);
        assert_eq!(counts.workers, 0);
        assert_eq!(counts.api_keys, 0);
        assert_eq!(counts.schedules, 0);
        assert_eq!(counts.workflows, 0);
        assert_eq!(counts.webhooks, 0);
        assert_eq!(counts.jobs_today, 0);
    }

    #[test]
    fn test_resource_counts_with_values() {
        let counts = ResourceCounts {
            active_jobs: 50,
            queues: 5,
            workers: 10,
            api_keys: 3,
            schedules: 2,
            workflows: 1,
            webhooks: 4,
            jobs_today: 1000,
        };

        assert_eq!(counts.active_jobs, 50);
        assert_eq!(counts.jobs_today, 1000);
    }

    #[test]
    fn test_usage_item_serialization() {
        let item = UsageItem {
            current: 50,
            limit: Some(100),
            percentage: Some(50.0),
            is_disabled: false,
        };

        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"current\":50"));
        assert!(json.contains("\"limit\":100"));
        assert!(json.contains("\"percentage\":50.0"));
    }

    #[test]
    fn test_usage_item_unlimited() {
        let item = UsageItem {
            current: 500,
            limit: None,
            percentage: None,
            is_disabled: false,
        };

        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"current\":500"));
    }

    #[test]
    fn test_usage_item_disabled() {
        let item = UsageItem {
            current: 0,
            limit: Some(0),
            percentage: None,
            is_disabled: true,
        };

        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"is_disabled\":true"));
    }

    #[test]
    fn usage_item_zero_limit_percentage_is_null_and_serializes() {
        let item = UsageItem {
            current: 0,
            limit: Some(0),
            percentage: None,
            is_disabled: true,
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["limit"], 0);
        assert_eq!(json["percentage"], serde_json::Value::Null);
        assert_eq!(json["is_disabled"], true);
    }

    #[test]
    fn test_usage_warning_serialization() {
        let warning = UsageWarning {
            resource: "active_jobs".to_string(),
            message: "You're approaching your limit".to_string(),
            severity: "warning".to_string(),
        };

        let json = serde_json::to_string(&warning).unwrap();
        assert!(json.contains("active_jobs"));
        assert!(json.contains("warning"));
        assert!(json.contains("approaching"));
    }
}
