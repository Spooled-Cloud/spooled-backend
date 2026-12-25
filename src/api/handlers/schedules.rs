//! Schedule handlers for recurring jobs
//!
//! CRUD operations for cron-based job schedules.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use tracing::{error, info};

use crate::announce::{JobSource, NewJob};
use crate::api::handlers::jobs::{enforce_new_queue_on, EnqueueGuardError};
use crate::api::handlers::require_queue_access;
use crate::api::middleware::limits::{
    check_active_jobs_added, check_job_limits, check_new_queue_limit_conn, check_payload_size,
    check_payload_size_generic, check_resource_limit_conn, daily_jobs_limit, limit_response,
    lock_resource, queue_name_exists, refund_daily_jobs, try_increment_daily_jobs, LimitCheckError,
};
use crate::api::middleware::validation::ValidatedJson;
use crate::api::AppState;
use crate::models::{
    columns, ApiKeyContext, CreateScheduleRequest, CreateScheduleResponse, CronSchedule, Schedule,
    UpdateScheduleRequest,
};
use crate::queue::settle;

/// Refuse to wake a paused schedule up when its queue is new and the plan has no
/// room for another. A paused schedule holds no queue, so any number of them
/// could be created one after another and then opened by a resume or a trigger.
/// Holds the queues lock until `tx` ends, like `POST /jobs`.
async fn enforce_schedule_queue(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: &str,
    queue_name: &str,
) -> Result<(), Response> {
    let known = queue_name_exists(&mut *tx, org_id, queue_name)
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to look up the schedule's queue");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to check limits").into_response()
        })?;
    enforce_new_queue_on(tx, org_id, queue_name, !known)
        .await
        .map_err(|guard| match guard {
            EnqueueGuardError::Database(e) => {
                error!(error = %e, "Failed to check the queue limit for a schedule");
                (StatusCode::INTERNAL_SERVER_ERROR, "Failed to check limits").into_response()
            }
            EnqueueGuardError::Limit(response) => response,
        })
}

async fn require_schedule_access(
    state: &AppState,
    ctx: &ApiKeyContext,
    schedule_id: &str,
) -> Result<(), (StatusCode, String)> {
    let queue_name: Option<String> = sqlx::query_scalar(
        "SELECT queue_name FROM schedules WHERE id = $1 AND organization_id = $2",
    )
    .bind(schedule_id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await
    .map_err(|e| {
        error!(error = %e, "Failed to authorize schedule");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to authorize schedule".to_string(),
        )
    })?;

    match queue_name {
        Some(queue) if ctx.can_access_queue(&queue) => Ok(()),
        _ => Err((StatusCode::NOT_FOUND, "Schedule not found".to_string())),
    }
}

/// Read a schedule and hold its row until `tx` ends. `activating` takes the lock
/// of the schedules cap first, in the order of create: read before it, two
/// parallel resumes of one schedule were charged twice.
async fn lock_schedule(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: &str,
    id: &str,
    activating: bool,
) -> Result<Schedule, Response> {
    let failed = |e: sqlx::Error| {
        error!(error = %e, "Failed to lock schedule");
        (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load schedule").into_response()
    };
    if activating {
        lock_resource(&mut *tx, org_id, "schedules")
            .await
            .map_err(failed)?;
    }
    sqlx::query_as(concat!(
        "SELECT ",
        columns!(schedules),
        " FROM schedules WHERE id = $1 AND organization_id = $2 FOR UPDATE"
    ))
    .bind(id)
    .bind(org_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(failed)?
    .ok_or_else(|| (StatusCode::NOT_FOUND, "Schedule not found").into_response())
}

fn next_run_from_now(schedule: &Schedule) -> Option<chrono::DateTime<Utc>> {
    CronSchedule::parse(&schedule.cron_expression)
        .ok()?
        .next_run_after_in_timezone(Utc::now(), &schedule.timezone)
}

/// 400 for a cron expression with no upcoming fire time.
fn never_runs_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        "Invalid cron expression: the schedule has no upcoming run time".to_string(),
    )
        .into_response()
}

/// A schedule as it is read: with how its last run went.
#[derive(Debug, serde::Serialize)]
pub struct ScheduleView {
    #[serde(flatten)]
    schedule: Schedule,
    /// `running` (its job has not ended), `success` or `failed` (its job was
    /// dead-lettered or cancelled, or the run could make none). `None`: never ran,
    /// or nobody knows any more, because the job was deleted.
    last_run_status: Option<&'static str>,
}

/// What [`ScheduleView::last_run_status`] says about the newest run.
fn last_run_status(run_status: &str, job_status: Option<&str>) -> Option<&'static str> {
    match job_status {
        Some("pending" | "scheduled" | "processing") => Some("running"),
        Some("completed") => Some("success"),
        Some(_) => Some("failed"),
        // The stored status says only whether a job was made.
        None => (run_status == "failed").then_some("failed"),
    }
}

/// Add the outcome of the last run to schedules, with one statement for all of them:
/// one probe of `idx_schedule_runs_schedule_started` and one of the jobs for each.
async fn with_last_run(
    pool: &sqlx::PgPool,
    org_id: &str,
    schedules: Vec<Schedule>,
) -> Result<Vec<ScheduleView>, sqlx::Error> {
    let ids: Vec<&str> = schedules.iter().map(|s| s.id.as_str()).collect();
    let runs: Vec<(String, String, Option<String>)> = sqlx::query_as(LAST_RUNS_SQL)
        .bind(&ids)
        .bind(org_id)
        .fetch_all(pool)
        .await?;
    let outcomes: HashMap<String, Option<&'static str>> = runs
        .into_iter()
        .map(|(id, run, job)| (id, last_run_status(&run, job.as_deref())))
        .collect();
    Ok(schedules
        .into_iter()
        .map(|schedule| ScheduleView {
            last_run_status: outcomes.get(&schedule.id).copied().flatten(),
            schedule,
        })
        .collect())
}

/// The newest run of each schedule in `$1` and the status of its job.
#[doc(hidden)]
pub const LAST_RUNS_SQL: &str = r#"
    SELECT asked.id, run.status, j.status
    FROM unnest($1::TEXT[]) AS asked(id)
    CROSS JOIN LATERAL (
        SELECT r.job_id, r.status
        FROM schedule_runs r
        WHERE r.schedule_id = asked.id
        ORDER BY r.started_at DESC, r.id DESC
        LIMIT 1
    ) run
    LEFT JOIN jobs j ON j.id = run.job_id AND j.organization_id = $2
"#;

/// List all schedules
///
/// GET /api/v1/schedules
///
/// Now uses authenticated org context instead of query parameter
pub async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Query(params): Query<ListSchedulesQuery>,
) -> Result<Json<Vec<ScheduleView>>, (StatusCode, String)> {
    // Use authenticated org context, ignore query param
    let org_id = &ctx.organization_id;
    let is_active = params.is_active_filter()?;

    // Use safe_limit() to enforce maximum. `queue_name`, `is_active` and `offset`
    // are what the Go and Python SDKs send; they used to be ignored, so a filtered
    // call returned every schedule and an offset loop re-read page one forever.
    // `id` breaks created_at ties so offset pages neither repeat nor skip rows.
    let schedules: Vec<Schedule> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(schedules),
        r#"
        FROM schedules
        WHERE organization_id = $1
          AND queue_in_key_scope(queue_name, $3::TEXT[])
          AND ($4::TEXT IS NULL OR queue_name = $4)
          AND ($5::BOOLEAN IS NULL OR is_active = $5)
        ORDER BY created_at DESC, id DESC
        LIMIT $2 OFFSET $6
        "#
    ))
    .bind(org_id)
    .bind(params.safe_limit()) // Use bounded limit
    .bind(ctx.queue_scope_filter())
    .bind(params.queue_name.as_deref())
    .bind(is_active)
    .bind(params.offset.unwrap_or(0) as i64)
    .fetch_all(state.db.pool())
    .await
    // Don't leak database error details
    .map_err(list_failed)?;

    with_last_run(state.db.pool(), org_id, schedules)
        .await
        .map(Json)
        .map_err(list_failed)
}

fn list_failed(e: sqlx::Error) -> (StatusCode, String) {
    error!(error = %e, "Failed to list schedules");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to list schedules".to_string(),
    )
}

/// Get a schedule by ID
///
/// GET /api/v1/schedules/{id}
///
/// Now checks organization isolation
pub async fn get(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> Result<Json<ScheduleView>, (StatusCode, String)> {
    require_schedule_access(&state, &ctx, &id).await?;
    let failed = |e: sqlx::Error| {
        error!(error = %e, "Failed to get schedule");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to get schedule".to_string(),
        )
    };
    let schedule: Option<Schedule> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(schedules),
        " FROM schedules WHERE id = $1 AND organization_id = $2"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await
    // Don't leak database error details
    .map_err(failed)?;

    with_last_run(
        state.db.pool(),
        &ctx.organization_id,
        schedule.into_iter().collect(),
    )
    .await
    .map_err(failed)?
    .pop()
    .map(Json)
    .ok_or((StatusCode::NOT_FOUND, "Schedule not found".to_string()))
}

/// Create a new schedule
///
/// POST /api/v1/schedules
///
/// Now uses authenticated org context.
/// SECURITY: Enforces plan limits before creating schedules.
pub async fn create(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    ValidatedJson(req): ValidatedJson<CreateScheduleRequest>,
) -> Result<(StatusCode, Json<CreateScheduleResponse>), axum::response::Response> {
    use axum::response::IntoResponse;
    let org_id = &ctx.organization_id;

    // Queue scope: a schedule is an indirect enqueue — a restricted key must not
    // schedule jobs into a queue outside its scope.
    crate::api::handlers::require_queue_access(&ctx, &req.queue_name)
        .map_err(IntoResponse::into_response)?;

    // Enforce plan payload size for schedule payload_template at creation time too.
    let payload_json = serde_json::to_string(&req.payload_template).unwrap_or_default();
    check_payload_size_generic(state.db.pool(), org_id, payload_json.len())
        .await
        .map_err(|e| match e {
            LimitCheckError::Database(msg) => {
                error!(error = %msg, "Failed to check payload size for schedule creation");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to check limits".to_string(),
                )
                    .into_response()
            }
            // Return 403 to match other plan-limit errors in this handler module.
            _ => (StatusCode::FORBIDDEN, e.to_string()).into_response(),
        })?;

    // Validate cron expression
    let cron = CronSchedule::parse(&req.cron_expression).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid cron expression: {}", e),
        )
            .into_response()
    })?;

    // Omitted retry/timeout come from the target queue's config. A schedule into a
    // queue that does not exist yet creates it (active schedules count as queues),
    // so it is charged against the plan's queue cap like a first enqueue.
    let queue_defaults = crate::api::middleware::limits::queue_job_defaults(
        state.db.pool(),
        &state.settings.queue,
        org_id,
        &req.queue_name,
    )
    .await
    .map_err(|e| {
        error!(error = %e, "Failed to read queue defaults for schedule creation");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to check limits".to_string(),
        )
            .into_response()
    })?;
    if !queue_defaults.exists {
        crate::api::middleware::limits::check_new_queue_limit(state.db.pool(), org_id, 1).await?;
    }

    // Calculate next run time in the schedule's timezone (stored as UTC). A
    // schedule with no next run would be stored with `next_run_at: null` and never
    // fire, so it is refused rather than reported as created.
    let next_run =
        cron.next_run_after_in_timezone(Utc::now(), req.timezone.as_deref().unwrap_or("UTC"));
    if next_run.is_none() {
        return Err(never_runs_response());
    }

    let id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now();

    // Enforce the schedules cap atomically under an advisory lock so concurrent
    // creates for this org cannot overshoot the plan limit.
    let tx_err = || {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create schedule".to_string(),
        )
            .into_response()
    };
    let mut tx = state.db.pool().begin().await.map_err(|e| {
        error!(error = %e, "Failed to begin transaction for schedule create");
        tx_err()
    })?;
    lock_resource(&mut tx, org_id, "schedules")
        .await
        .map_err(|e| {
            error!(error = %e, "Failed to acquire schedule limit lock");
            tx_err()
        })?;
    // Propagate the STRUCTURED limit response (JSON with code "QUOTA_EXCEEDED"),
    // matching every other create handler — previously this returned a plain-text
    // 429 so SDKs classified schedule-quota errors as UNKNOWN_ERROR.
    check_resource_limit_conn(&mut tx, org_id, "schedules", 1).await?;
    // Same queues lock as POST /jobs. The check above this transaction reads
    // the count with no lock, so a first schedule for one name and a first
    // job for another both saw zero and both committed. Re-check after the
    // lock; an existing queue still does not take it.
    if !queue_defaults.exists {
        lock_resource(&mut tx, org_id, "queues")
            .await
            .map_err(|e| {
                error!(error = %e, "Failed to acquire queue limit lock");
                tx_err()
            })?;
        let still_new = match queue_name_exists(&mut tx, org_id, &req.queue_name).await {
            Ok(exists) => !exists,
            Err(e) => {
                error!(error = %e, "Failed to re-check queue existence for schedule");
                return Err(tx_err());
            }
        };
        if still_new {
            check_new_queue_limit_conn(&mut tx, org_id, 1).await?;
        }
    }

    sqlx::query(
        r#"
        INSERT INTO schedules (
            id, organization_id, name, description, cron_expression, timezone,
            queue_name, payload_template, priority, max_retries, timeout_seconds,
            is_active, next_run_at, tags, metadata, created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, TRUE, $12, $13, $14, $15, $15)
        "#,
    )
    .bind(&id)
    .bind(org_id)
    .bind(&req.name)
    .bind(&req.description)
    .bind(&req.cron_expression)
    .bind(req.timezone.as_deref().unwrap_or("UTC"))
    .bind(&req.queue_name)
    .bind(&req.payload_template)
    .bind(req.priority.unwrap_or(0))
    .bind(
        req.max_retries
            .unwrap_or(queue_defaults.max_retries)
            .clamp(0, 100),
    )
    .bind(
        req.timeout_seconds
            .unwrap_or(queue_defaults.timeout_seconds)
            .clamp(1, 86400),
    )
    .bind(next_run)
    .bind(&req.tags)
    .bind(&req.metadata)
    .bind(now)
    .execute(&mut *tx)
    .await
    // Don't leak database error details
    .map_err(|e| {
        error!(error = %e, "Failed to create schedule");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create schedule".to_string(),
        )
            .into_response()
    })?;

    tx.commit().await.map_err(|e| {
        error!(error = %e, "Failed to commit schedule create");
        tx_err()
    })?;

    info!(schedule_id = %id, name = %req.name, "Schedule created");

    Ok((
        StatusCode::CREATED,
        Json(CreateScheduleResponse {
            id,
            name: req.name,
            cron_expression: req.cron_expression,
            next_run_at: next_run,
        }),
    ))
}

/// Update a schedule
///
/// PUT /api/v1/schedules/{id}
///
pub async fn update(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
    ValidatedJson(req): ValidatedJson<UpdateScheduleRequest>,
) -> Result<Json<Schedule>, Response> {
    let org_id = &ctx.organization_id;
    let internal = |msg: &str| (StatusCode::INTERNAL_SERVER_ERROR, msg.to_string()).into_response();
    require_schedule_access(&state, &ctx, &id)
        .await
        .map_err(IntoResponse::into_response)?;

    // Create and each cron tick refuse a template over the plan's payload cap.
    // This request only had the 1MB field check, so a free-plan template between
    // that cap and 1MB was stored, and every later tick recorded a failed run
    // and still advanced next_run_at. Reject it before the UPDATE, so a refusal
    // leaves the stored fire time alone. A template already on the row is left
    // to those later ticks: a name-only update of a grandfathered schedule
    // should not start failing.
    if let Some(payload) = &req.payload_template {
        let payload_json = serde_json::to_string(payload).unwrap_or_default();
        check_payload_size_generic(state.db.pool(), org_id, payload_json.len())
            .await
            .map_err(|e| match e {
                LimitCheckError::Database(msg) => {
                    error!(error = %msg, "Failed to check payload size for schedule update");
                    internal("Failed to update schedule")
                }
                _ => (StatusCode::FORBIDDEN, e.to_string()).into_response(),
            })?;
    }

    if let Some(queue_name) = &req.queue_name {
        require_queue_access(&ctx, queue_name).map_err(IntoResponse::into_response)?;
    }

    // Everything below reads and writes the schedule under its lock: a fire
    // that is under way comes first or finds the change.
    let mut tx = state.db.pool().begin().await.map_err(|e| {
        error!(error = %e, "Failed to begin transaction for schedule update");
        internal("Failed to update schedule")
    })?;
    let current = lock_schedule(&mut tx, org_id, &id, req.is_active == Some(true)).await?;

    // The stored time stays unless the times change or a pause ends. It may be due
    // already, and a form that is saved sends the expression again, changed or
    // not: today's run was dropped when somebody renamed the schedule just then.
    let cron_expression = req
        .cron_expression
        .as_deref()
        .unwrap_or(&current.cron_expression);
    let timezone = req.timezone.as_deref().unwrap_or(&current.timezone);
    let new_times = cron_expression != current.cron_expression || timezone != current.timezone;
    let reactivating = req.is_active == Some(true) && !current.is_active;
    let next_run = if new_times {
        let cron = CronSchedule::parse(cron_expression).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid cron expression: {}", e),
            )
                .into_response()
        })?;
        // Same rule as create: an update must not leave a schedule that never fires
        // (and `COALESCE` below would otherwise keep the old next_run_at).
        Some(
            cron.next_run_after_in_timezone(Utc::now(), timezone)
                .ok_or_else(never_runs_response)?,
        )
    } else if reactivating {
        next_run_from_now(&current)
    } else {
        None
    };

    // `is_active: true` on a paused schedule takes a schedules slot, so it pays
    // the same cap as create and /resume; without this, pause -> create -> PUT
    // is_active overshot the plan.
    if reactivating {
        check_resource_limit_conn(&mut tx, org_id, "schedules", 1).await?;
    }
    let queue_name = req.queue_name.as_deref().unwrap_or(&current.queue_name);
    let active = req.is_active.unwrap_or(current.is_active);
    if active && (reactivating || queue_name != current.queue_name) {
        enforce_schedule_queue(&mut tx, org_id, queue_name).await?;
    }

    let schedule: Option<Schedule> = sqlx::query_as(concat!(
        r#"
        UPDATE schedules
        SET
            name = COALESCE($3, name),
            description = COALESCE($4, description),
            cron_expression = COALESCE($5, cron_expression),
            timezone = COALESCE($6, timezone),
            payload_template = COALESCE($7, payload_template),
            priority = COALESCE($8, priority),
            max_retries = COALESCE($9, max_retries),
            timeout_seconds = COALESCE($10, timeout_seconds),
            is_active = COALESCE($11, is_active),
            next_run_at = COALESCE($12, next_run_at),
            tags = COALESCE($13, tags),
            metadata = COALESCE($14, metadata),
            queue_name = COALESCE($15, queue_name),
            updated_at = NOW()
        WHERE id = $1 AND organization_id = $2
        RETURNING "#,
        columns!(schedules)
    ))
    .bind(&id)
    .bind(org_id)
    .bind(&req.name)
    .bind(&req.description)
    .bind(&req.cron_expression)
    .bind(&req.timezone)
    .bind(&req.payload_template)
    .bind(req.priority)
    .bind(req.max_retries)
    .bind(req.timeout_seconds)
    .bind(req.is_active)
    .bind(next_run)
    .bind(&req.tags)
    .bind(&req.metadata)
    .bind(&req.queue_name)
    .fetch_optional(&mut *tx)
    .await
    // Don't leak database error details
    .map_err(|e| {
        error!(error = %e, "Failed to update schedule");
        internal("Failed to update schedule")
    })?;

    tx.commit().await.map_err(|e| {
        error!(error = %e, "Failed to commit schedule update");
        internal("Failed to update schedule")
    })?;

    schedule
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Schedule not found".to_string()).into_response())
}

/// Delete a schedule
///
/// DELETE /api/v1/schedules/{id}
///
pub async fn delete(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    require_schedule_access(&state, &ctx, &id).await?;
    let result = sqlx::query("DELETE FROM schedules WHERE id = $1 AND organization_id = $2")
        .bind(&id)
        .bind(&ctx.organization_id)
        .execute(state.db.pool())
        .await
        // Don't leak database error details
        .map_err(|e| {
            error!(error = %e, "Failed to delete schedule");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to delete schedule".to_string(),
            )
        })?;

    if result.rows_affected() == 0 {
        return Err((StatusCode::NOT_FOUND, "Schedule not found".to_string()));
    }

    info!(schedule_id = %id, org_id = %ctx.organization_id, "Schedule deleted");
    Ok(StatusCode::NO_CONTENT)
}

/// Pause a schedule
///
/// POST /api/v1/schedules/{id}/pause
///
pub async fn pause(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> Result<Json<Schedule>, (StatusCode, String)> {
    require_schedule_access(&state, &ctx, &id).await?;
    let schedule: Option<Schedule> = sqlx::query_as(concat!(
        r#"
        UPDATE schedules
        SET is_active = FALSE, updated_at = NOW()
        WHERE id = $1 AND organization_id = $2
        RETURNING "#,
        columns!(schedules)
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await
    // Don't leak database error details
    .map_err(|e| {
        error!(error = %e, "Failed to pause schedule");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to pause schedule".to_string(),
        )
    })?;

    schedule
        .map(Json)
        .ok_or((StatusCode::NOT_FOUND, "Schedule not found".to_string()))
}

/// Resume a schedule
///
/// POST /api/v1/schedules/{id}/resume
///
pub async fn resume(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> Result<Json<Schedule>, Response> {
    require_schedule_access(&state, &ctx, &id)
        .await
        .map_err(|(status, msg)| (status, msg).into_response())?;
    let mut tx = state.db.pool().begin().await.map_err(|e| {
        error!(error = %e, "Failed to begin transaction for schedule resume");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resume schedule".to_string(),
        )
            .into_response()
    })?;
    let current = lock_schedule(&mut tx, &ctx.organization_id, &id, true).await?;
    // It is not paused. Its next run may be due already, and stays.
    if current.is_active && current.next_run_at.is_some() {
        return Ok(Json(current));
    }
    let next_run = next_run_from_now(&current);

    // Resuming a paused schedule re-consumes a schedules slot. Enforce the same
    // cap as create so pause→create→resume cannot overshoot.
    if !current.is_active {
        check_resource_limit_conn(&mut tx, &ctx.organization_id, "schedules", 1).await?;
        enforce_schedule_queue(&mut tx, &ctx.organization_id, &current.queue_name).await?;
    }

    let schedule: Option<Schedule> = sqlx::query_as(concat!(
        r#"
        UPDATE schedules
        SET is_active = TRUE, next_run_at = $2, updated_at = NOW()
        WHERE id = $1 AND organization_id = $3
        RETURNING "#,
        columns!(schedules)
    ))
    .bind(&id)
    .bind(next_run)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await
    // Don't leak database error details
    .map_err(|e| {
        error!(error = %e, "Failed to resume schedule");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resume schedule".to_string(),
        )
            .into_response()
    })?;

    tx.commit().await.map_err(|e| {
        error!(error = %e, "Failed to commit schedule resume");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to resume schedule".to_string(),
        )
            .into_response()
    })?;

    schedule
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Schedule not found".to_string()).into_response())
}

/// Trigger a schedule immediately
///
/// POST /api/v1/schedules/{id}/trigger
///
pub async fn trigger(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> Result<Json<TriggerResponse>, Response> {
    settle::to_the_end(trigger_schedule(state, ctx, id)).await
}

/// [`trigger`], from the quota to the announcement.
async fn trigger_schedule(
    state: AppState,
    ctx: ApiKeyContext,
    id: String,
) -> Result<Json<TriggerResponse>, Response> {
    // Queue scope: firing a schedule is an indirect enqueue into its queue. Out of
    // the key's scope it does not exist, as for every other call.
    require_schedule_access(&state, &ctx, &id)
        .await
        .map_err(IntoResponse::into_response)?;
    // Get schedule with org check
    let schedule: Option<Schedule> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(schedules),
        " FROM schedules WHERE id = $1 AND organization_id = $2"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await
    // Don't expose database error details
    .map_err(|e| {
        error!(error = %e, "Failed to get schedule for trigger");
        (StatusCode::INTERNAL_SERVER_ERROR, "Failed to get schedule").into_response()
    })?;

    let schedule =
        schedule.ok_or_else(|| (StatusCode::NOT_FOUND, "Schedule not found").into_response())?;

    // A schedule stored before queue names were held to the claim rules (length
    // 1-100, no spaces) must not enqueue a job claim will reject.
    if !crate::models::is_claimable_queue_name(&schedule.queue_name) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "code": "VALIDATION_ERROR",
                "message": "Queue name must be 1-100 characters and only letters, digits, '-', '_' or '.'",
            })),
        )
            .into_response());
    }

    // Check job limits before creating a job from the schedule trigger. Use the same
    // check_job_limits/check_payload_size helpers the direct enqueue path uses so a
    // triggered job over quota returns the structured 429 `QUOTA_EXCEEDED` (and an
    // oversized template returns 413), instead of the plain-text 403 SDKs
    // misclassified as UNKNOWN_ERROR.
    check_job_limits(state.db.pool(), &ctx.organization_id, 1).await?;

    // Also enforce plan payload size for the schedule's payload template.
    let payload_json = serde_json::to_string(&schedule.payload_template).unwrap_or_default();
    check_payload_size(state.db.pool(), &ctx.organization_id, payload_json.len()).await?;

    // Create job immediately
    let job_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now();

    // Reserve the daily quota slot BEFORE inserting. check_job_limits above only reads a
    // snapshot of today's count: N concurrent triggers can each observe a count under the
    // cap, all insert, and all increment afterwards, so the cap was only ever enforced
    // against stale data and got overshot in proportion to concurrency. This atomic
    // reserve-then-insert is the real gate; the check above stays because it still guards
    // the soft active_jobs limit and produces the structured error body.
    let daily_limit = daily_jobs_limit(state.db.pool(), &ctx.organization_id)
        .await
        .unwrap_or(-1);
    let quota_reserved = match try_increment_daily_jobs(
        state.db.pool(),
        &ctx.organization_id,
        1,
        daily_limit,
    )
    .await
    {
        Ok(count) if count >= 0 => true,
        Ok(_) => {
            // Over the daily cap. Rebuild the body via check_job_limits so this keeps
            // answering 429 `QUOTA_EXCEEDED` as of v0.1.91 — SDKs classify a bare
            // plain-text rejection as UNKNOWN_ERROR and do not surface it as a quota
            // problem. Nothing was inserted yet, so there is nothing to unwind.
            let response = check_job_limits(state.db.pool(), &ctx.organization_id, 1)
                .await
                .err()
                .unwrap_or_else(|| {
                    (StatusCode::TOO_MANY_REQUESTS, "Daily job limit reached").into_response()
                });
            return Err(response);
        }
        Err(e) => {
            // Counter DB error: fall through and trigger anyway, as this endpoint always
            // has. A counter outage must not turn into a refused trigger. No reservation
            // was taken, so a later insert failure must not refund one.
            tracing::warn!(error = %e, org_id = %ctx.organization_id, "Failed to reserve daily job quota for schedule trigger");
            false
        }
    };

    // One transaction with both caps, as for POST /jobs: a trigger may open the
    // queue of a paused schedule, and it puts one more job into the queue.
    let failed = |e: sqlx::Error| {
        // Don't expose database error details
        error!(error = %e, "Failed to create job from schedule trigger");
        (StatusCode::INTERNAL_SERVER_ERROR, "Failed to create job").into_response()
    };
    let inserted: Result<(), Response> = async {
        let mut tx = state.db.pool().begin().await.map_err(failed)?;
        // The schedule before its queue, in the order of resume, update and cron:
        // the other way round the two end in a deadlock.
        lock_schedule(&mut tx, &ctx.organization_id, &id, false).await?;
        enforce_schedule_queue(&mut tx, &ctx.organization_id, &schedule.queue_name).await?;
        sqlx::query(
            r#"
            INSERT INTO jobs (
                id, organization_id, queue_name, status, payload, priority,
                max_retries, timeout_seconds, tags, created_at, updated_at
            )
            VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, $8, $9, $9)
            "#,
        )
        .bind(&job_id)
        .bind(&schedule.organization_id) // Uses org from schedule (already verified)
        .bind(&schedule.queue_name)
        .bind(&schedule.payload_template)
        .bind(schedule.priority)
        .bind(schedule.max_retries)
        .bind(schedule.timeout_seconds)
        .bind(&schedule.tags)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        // With the job, so that no run is missing in the history.
        sqlx::query(
            r#"
            INSERT INTO schedule_runs (id, schedule_id, job_id, status, started_at, completed_at)
            VALUES (gen_random_uuid()::TEXT, $1, $2, 'completed', $3, $3)
            "#,
        )
        .bind(&id)
        .bind(&job_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        sqlx::query(
            r#"
            UPDATE schedules
            SET last_run_at = $2, run_count = run_count + 1, updated_at = $2
            WHERE id = $1 AND organization_id = $3
            "#,
        )
        .bind(&id)
        .bind(now)
        .bind(&ctx.organization_id)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        check_active_jobs_added(&mut tx, &ctx.organization_id, 1)
            .await
            .map_err(limit_response)?;
        tx.commit().await.map_err(failed)
    }
    .await;

    if let Err(response) = inserted {
        // Hand the reservation back: no job exists, so keeping the slot would shrink the
        // org's day for every failed insert. Must go through refund_daily_jobs — a negative
        // increment_daily_jobs assigns rather than adds across the daily reset, so a refund
        // landing after midnight would drive the counter negative and hand out free quota.
        if quota_reserved {
            if let Err(refund_err) =
                refund_daily_jobs(state.db.pool(), &ctx.organization_id, 1).await
            {
                tracing::warn!(error = %refund_err, org_id = %ctx.organization_id, "Failed to refund reserved daily job quota after schedule trigger insert failed");
            }
        }
        return Err(response);
    }

    info!(schedule_id = %id, job_id = %job_id, org_id = %ctx.organization_id, "Schedule triggered manually");

    // Daily counter already reserved before the insert above — no post-hoc increment here.

    state.outgoing_webhooks.spawn_dispatch(
        ctx.organization_id.clone(),
        "schedule.triggered".to_string(),
        id.clone(),
        serde_json::json!({
            "schedule_id": id,
            "job_id": job_id,
            "queue_name": schedule.queue_name,
        }),
    );
    state.announcer().job_created(
        &ctx.organization_id,
        NewJob {
            id: &job_id,
            queue_name: &schedule.queue_name,
            priority: schedule.priority,
            status: "pending",
        },
        JobSource::ScheduleTrigger(&id),
    );

    Ok(Json(TriggerResponse {
        job_id,
        triggered_at: now,
    }))
}

/// Get schedule history
///
/// GET /api/v1/schedules/{id}/history
///
/// `status` and `completed_at` follow the job a run enqueued, so a run does not
/// read `completed` while its job is still waiting. The stored
/// `schedule_runs.status` only says whether the enqueue worked (it is
/// `completed` the moment the job exists), so it is used as is only when there
/// is no job to look at (a run that failed to enqueue, or whose job retention
/// removed). With a job: `pending`/`scheduled` -> `pending` (`completed_at`
/// null), `processing` -> `running` (null), `completed` -> `completed`,
/// `failed`/`deadletter`/`cancelled` -> `failed` (both with the job's
/// `completed_at`, the run's when the job has none). The response only ever
/// uses `pending|running|completed|failed`; `job_status` is the raw job status.
pub async fn history(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
    Query(params): Query<HistoryQuery>,
) -> Result<Json<Vec<ScheduleRunRecord>>, (StatusCode, String)> {
    require_schedule_access(&state, &ctx, &id).await?;
    // First verify the schedule belongs to this organization
    let schedule_exists: Option<(String,)> =
        sqlx::query_as("SELECT id FROM schedules WHERE id = $1 AND organization_id = $2")
            .bind(&id)
            .bind(&ctx.organization_id)
            .fetch_optional(state.db.pool())
            .await
            // Don't leak database error details (BEOPS-27)
            .map_err(|e| {
                error!(error = %e, schedule_id = %id, "Failed to look up schedule for history");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to get schedule history".to_string(),
                )
            })?;

    if schedule_exists.is_none() {
        return Err((StatusCode::NOT_FOUND, "Schedule not found".to_string()));
    }

    // Use safe_limit() to enforce maximum
    let rows: Vec<ScheduleRunRow> = sqlx::query_as(
        r#"
        SELECT sr.id, sr.schedule_id, sr.job_id, sr.status, sr.error_message,
               sr.started_at, sr.completed_at, j.status AS job_status,
               -- Dead-letter and cancel paths only touch `updated_at`, so a
               -- failed job's last update is when it finished.
               COALESCE(
                   j.completed_at,
                   CASE WHEN j.status IN ('failed', 'deadletter', 'cancelled')
                        THEN j.updated_at END
               ) AS job_completed_at
        FROM schedule_runs sr
        LEFT JOIN jobs j ON j.id = sr.job_id AND j.organization_id = $3
        WHERE sr.schedule_id = $1
        ORDER BY sr.started_at DESC, sr.id DESC
        LIMIT $2
        "#,
    )
    .bind(&id)
    .bind(params.safe_limit()) // Use bounded limit
    .bind(&ctx.organization_id)
    .fetch_all(state.db.pool())
    .await
    // Don't leak database error details
    .map_err(|e| {
        error!(error = %e, "Failed to get schedule history");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to get schedule history".to_string(),
        )
    })?;

    Ok(Json(
        rows.into_iter().map(ScheduleRunRow::into_record).collect(),
    ))
}

/// Query parameters for listing schedules
///
/// Removed organization_id query param - now uses auth context only
#[derive(Debug, Deserialize)]
pub struct ListSchedulesQuery {
    /// Organization_id in query is IGNORED - use auth context instead
    /// Kept for backwards compatibility but not used
    #[serde(skip)]
    pub _organization_id: Option<String>,
    pub limit: Option<u32>,
    /// Only schedules targeting this queue.
    pub queue_name: Option<String>,
    /// `true` / `false` (also `1` / `0`, any case); see `is_active_filter`.
    pub is_active: Option<String>,
    /// Rows to skip, newest first.
    pub offset: Option<u32>,
}

impl ListSchedulesQuery {
    /// Get limit with enforced maximum to prevent memory exhaustion
    pub fn safe_limit(&self) -> i64 {
        const MAX_SCHEDULE_LIMIT: u32 = 500;
        self.limit.unwrap_or(100).min(MAX_SCHEDULE_LIMIT) as i64
    }

    /// The `is_active` filter. Anything but a boolean is a 400: silently
    /// ignoring an unreadable filter is how every schedule came back before.
    pub fn is_active_filter(&self) -> Result<Option<bool>, (StatusCode, String)> {
        match self.is_active.as_deref().map(str::to_ascii_lowercase) {
            None => Ok(None),
            Some(v) if v == "true" || v == "1" => Ok(Some(true)),
            Some(v) if v == "false" || v == "0" => Ok(Some(false)),
            Some(_) => Err((
                StatusCode::BAD_REQUEST,
                "is_active must be true or false".to_string(),
            )),
        }
    }
}

/// Query parameters for org context
#[derive(Debug, Deserialize)]
pub struct OrgQuery {
    pub organization_id: Option<String>,
}

/// Query parameters for history
///
#[derive(Debug, Deserialize)]
pub struct HistoryQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

impl HistoryQuery {
    /// Get limit with enforced maximum to prevent DoS
    pub fn safe_limit(&self) -> i64 {
        const MAX_HISTORY_LIMIT: u32 = 500;
        self.limit.unwrap_or(50).min(MAX_HISTORY_LIMIT) as i64
    }
}

/// Response for manual trigger
#[derive(Debug, serde::Serialize)]
pub struct TriggerResponse {
    pub job_id: String,
    pub triggered_at: chrono::DateTime<Utc>,
}

/// Schedule run record
#[derive(Debug, serde::Serialize)]
pub struct ScheduleRunRecord {
    pub id: String,
    pub schedule_id: String,
    pub job_id: Option<String>,
    /// `pending`, `running`, `completed` or `failed`: the enqueued job's
    /// outcome while the job exists, the stored run status otherwise.
    pub status: String,
    pub error_message: Option<String>,
    pub started_at: chrono::DateTime<Utc>,
    /// When the run finished: the job's `completed_at` once the job is
    /// terminal, `null` while it is still `pending` or `running`.
    pub completed_at: Option<chrono::DateTime<Utc>>,
    /// Current status of the job this run enqueued (`pending`, `processing`,
    /// `completed`, ...). `None` when the run created no job or the job has
    /// since been removed by retention.
    pub job_status: Option<String>,
}

/// A `schedule_runs` row joined with the job it enqueued.
#[derive(Debug, sqlx::FromRow)]
struct ScheduleRunRow {
    id: String,
    schedule_id: String,
    job_id: Option<String>,
    status: String,
    error_message: Option<String>,
    started_at: chrono::DateTime<Utc>,
    completed_at: Option<chrono::DateTime<Utc>>,
    job_status: Option<String>,
    job_completed_at: Option<chrono::DateTime<Utc>>,
}

impl ScheduleRunRow {
    fn into_record(self) -> ScheduleRunRecord {
        let (status, completed_at) = effective_run_outcome(
            &self.status,
            self.completed_at,
            self.job_status.as_deref(),
            self.job_completed_at,
        );
        ScheduleRunRecord {
            id: self.id,
            schedule_id: self.schedule_id,
            job_id: self.job_id,
            status,
            error_message: self.error_message,
            started_at: self.started_at,
            completed_at,
            job_status: self.job_status,
        }
    }
}

/// The `status` and `completed_at` a history entry reports (see [`history`]).
///
/// Without a joined job (`job_status` `None`: no job was enqueued, or retention
/// removed it) the stored run status and time are kept.
fn effective_run_outcome(
    stored_status: &str,
    stored_completed_at: Option<chrono::DateTime<Utc>>,
    job_status: Option<&str>,
    job_completed_at: Option<chrono::DateTime<Utc>>,
) -> (String, Option<chrono::DateTime<Utc>>) {
    match job_status {
        Some("pending" | "scheduled") => ("pending".to_string(), None),
        Some("processing") => ("running".to_string(), None),
        Some("completed") => (
            "completed".to_string(),
            job_completed_at.or(stored_completed_at),
        ),
        Some("failed" | "deadletter" | "cancelled") => (
            "failed".to_string(),
            job_completed_at.or(stored_completed_at),
        ),
        _ => (stored_status.to_string(), stored_completed_at),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_schedules_query_defaults() {
        let query = ListSchedulesQuery {
            _organization_id: None,
            limit: None,
            queue_name: None,
            is_active: None,
            offset: None,
        };
        assert!(query._organization_id.is_none());
        assert!(query.limit.is_none());
        assert_eq!(query.is_active_filter(), Ok(None));
    }

    #[test]
    fn test_trigger_response_serialization() {
        let response = TriggerResponse {
            job_id: "job-123".to_string(),
            triggered_at: Utc::now(),
        };
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("job-123"));
    }

    #[test]
    fn test_effective_run_outcome_follows_the_job() {
        let run_at = Utc::now() - chrono::Duration::seconds(30);
        let job_at = Utc::now();

        for (job, want) in [
            ("pending", "pending"),
            ("scheduled", "pending"),
            ("processing", "running"),
        ] {
            let (status, done) =
                effective_run_outcome("completed", Some(run_at), Some(job), Some(job_at));
            assert_eq!(status, want, "job {job}");
            assert_eq!(done, None, "job {job} is not finished");
        }

        let (status, done) =
            effective_run_outcome("completed", Some(run_at), Some("completed"), Some(job_at));
        assert_eq!((status.as_str(), done), ("completed", Some(job_at)));

        for job in ["failed", "deadletter", "cancelled"] {
            let (status, done) =
                effective_run_outcome("completed", Some(run_at), Some(job), Some(job_at));
            assert_eq!((status.as_str(), done), ("failed", Some(job_at)), "{job}");
            // A terminal job without its own completed_at falls back to the run's.
            let (_, done) = effective_run_outcome("completed", Some(run_at), Some(job), None);
            assert_eq!(done, Some(run_at), "{job}");
        }
    }

    #[test]
    fn test_effective_run_outcome_keeps_stored_status_without_a_job() {
        let run_at = Utc::now();
        assert_eq!(
            effective_run_outcome("failed", Some(run_at), None, None),
            ("failed".to_string(), Some(run_at))
        );
        assert_eq!(
            effective_run_outcome("completed", Some(run_at), None, None),
            ("completed".to_string(), Some(run_at))
        );
    }
}
