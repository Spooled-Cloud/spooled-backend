//! Queue handlers

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde::Deserialize;

use crate::api::handlers::require_queue_access;
use crate::api::middleware::limits::{check_resource_limit_conn, lock_resource};
use crate::api::middleware::ValidatedJson;
use crate::api::AppState;
use crate::error::{AppError, AppResult};
use crate::models::{
    columns, ApiKeyContext, PauseQueueRequest, PauseQueueResponse, QueueConfig, QueueConfigSummary,
    QueueStats, ResumeQueueResponse, UpsertQueueConfigRequest,
};

/// Maximum queues per page
const MAX_QUEUES_PER_PAGE: i64 = 100;

/// List all queues with their configurations.
///
/// Returns the union of:
/// 1. Explicitly configured queues from `queue_config` (authoritative settings).
/// 2. "Implicit" queues that have jobs but no `queue_config` row (e.g. created on
///    the fly by webhook ingestion or `POST /jobs`). Implicit queues are reported
///    with the org's default config so they aren't invisible to operators.
pub async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
) -> AppResult<Json<Vec<QueueConfigSummary>>> {
    let configs = sqlx::query_as::<_, QueueConfig>(concat!(
        "SELECT ",
        columns!(queue_config),
        " FROM queue_config WHERE organization_id = $1 ORDER BY queue_name ASC LIMIT $2"
    ))
    .bind(&ctx.organization_id)
    .bind(MAX_QUEUES_PER_PAGE)
    .fetch_all(state.db.pool())
    .await?;

    let mut seen: std::collections::HashSet<String> =
        configs.iter().map(|c| c.queue_name.clone()).collect();
    let mut summaries: Vec<QueueConfigSummary> = configs.into_iter().map(Into::into).collect();

    // Backfill implicit queues (jobs exist but no queue_config row).
    let implicit: Vec<(String,)> = sqlx::query_as(
        r#"
        SELECT DISTINCT queue_name
        FROM jobs
        WHERE organization_id = $1
          AND queue_name NOT IN (
              SELECT queue_name FROM queue_config WHERE organization_id = $1
          )
        ORDER BY queue_name ASC
        LIMIT $2
        "#,
    )
    .bind(&ctx.organization_id)
    .bind(MAX_QUEUES_PER_PAGE)
    .fetch_all(state.db.pool())
    .await?;

    for (name,) in implicit {
        if seen.insert(name.clone()) {
            summaries.push(QueueConfigSummary {
                queue_name: name,
                max_retries: state.settings.queue.default_max_retries,
                default_timeout: state.settings.queue.default_timeout_secs,
                rate_limit: None,
                enabled: true,
            });
        }
    }

    // Queue scope: a restricted key only sees its own queues.
    summaries.retain(|s| ctx.can_access_queue(&s.queue_name));

    summaries.sort_by(|a, b| a.queue_name.cmp(&b.queue_name));
    summaries.truncate(MAX_QUEUES_PER_PAGE as usize);

    Ok(Json(summaries))
}

/// Validate queue name for safe characters
fn validate_queue_name_param(name: &str) -> Result<(), AppError> {
    if name.is_empty() || name.len() > 100 {
        return Err(AppError::BadRequest(
            "Invalid queue name length".to_string(),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(AppError::BadRequest(
            "Queue name contains invalid characters".to_string(),
        ));
    }
    Ok(())
}

/// A queue name `PUT /queues/{name}/config` may create: the rules a job's
/// `queue_name` follows, so a configured queue can also be enqueued into. The
/// path name was not validated at all, so names with spaces, unicode
/// punctuation or 100+ characters created unusable queues that still counted
/// against the plan's queue cap.
fn validate_configurable_queue_name(name: &str) -> Result<(), AppError> {
    validate_queue_name_param(name)?;
    if name.starts_with('.') || name.starts_with('-') {
        return Err(AppError::BadRequest(
            "Queue name cannot start with a dot or a dash".to_string(),
        ));
    }
    Ok(())
}

/// Get queue configuration by name.
///
/// Falls back to a synthesized default config if the queue exists implicitly
/// (jobs are present but no `queue_config` row has been written yet). This
/// keeps `GET /queues/{name}` consistent with `GET /queues/{name}/stats` and
/// the dashboard view, both of which already see implicit queues.
pub async fn get(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(name): Path<String>,
) -> AppResult<Json<QueueConfig>> {
    validate_queue_name_param(&name)?;
    require_queue_access(&ctx, &name)?;

    if let Some(config) = sqlx::query_as::<_, QueueConfig>(concat!(
        "SELECT ",
        columns!(queue_config),
        " FROM queue_config WHERE queue_name = $1 AND organization_id = $2"
    ))
    .bind(&name)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    {
        return Ok(Json(config));
    }

    // No explicit config row: check whether this queue exists implicitly via jobs.
    let (exists,): (bool,) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE organization_id = $1 AND queue_name = $2)",
    )
    .bind(&ctx.organization_id)
    .bind(&name)
    .fetch_one(state.db.pool())
    .await?;

    if !exists {
        return Err(AppError::NotFound("Queue not found".to_string()));
    }

    let now = Utc::now();
    Ok(Json(QueueConfig {
        id: format!("implicit:{}", name),
        organization_id: ctx.organization_id.clone(),
        queue_name: name,
        max_retries: state.settings.queue.default_max_retries,
        default_timeout: state.settings.queue.default_timeout_secs,
        rate_limit: None,
        enabled: true,
        settings: serde_json::json!({"implicit": true}),
        created_at: now,
        updated_at: now,
    }))
}

/// Update or create queue configuration
///
/// Now uses authenticated organization context.
/// SECURITY: Enforces plan limits before creating NEW queues.
///
/// The body is validated (`max_retries` 0-100, `default_timeout` 1-86400,
/// `rate_limit` 1-100000) and so is the path's queue name. Neither was: a
/// stored `default_timeout` of 172800 made every later enqueue to the queue a
/// 500, because jobs inherit it and the jobs table refuses it.
pub async fn update_config(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(name): Path<String>,
    ValidatedJson(request): ValidatedJson<UpsertQueueConfigRequest>,
) -> AppResult<Json<QueueConfig>> {
    validate_configurable_queue_name(&name)?;
    require_queue_access(&ctx, &name)?;
    // Enforce the queues cap atomically: an advisory lock serializes concurrent
    // config-creates for this org, so two requests can't both see "not existing"
    // and both insert past the plan limit.
    let mut tx = state.db.pool().begin().await?;
    lock_resource(&mut tx, &ctx.organization_id, "queues").await?;

    // Check if queue already exists (to distinguish create vs update).
    // Load the row so omitted upsert fields keep current values — unwrap_or(default)
    // would re-enable a paused queue and replace settings with {}.
    let existing: Option<QueueConfig> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(queue_config),
        " FROM queue_config WHERE queue_name = $1 AND organization_id = $2"
    ))
    .bind(&name)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await?;

    // Only check the limit when this creates a NEW queue. A queue that already
    // exists implicitly (it holds jobs, or an active schedule targets it) is
    // already counted, so configuring it must not be charged a second slot.
    if existing.is_none() && !queue_exists_implicitly(&mut tx, &ctx.organization_id, &name).await? {
        if let Err(response) =
            check_resource_limit_conn(&mut tx, &ctx.organization_id, "queues", 1).await
        {
            return Err(AppError::LimitExceeded(Box::new(response)));
        }
    }

    let max_retries = request.max_retries.unwrap_or_else(|| {
        existing
            .as_ref()
            .map(|e| e.max_retries)
            .unwrap_or(state.settings.queue.default_max_retries)
    });
    let default_timeout = request.default_timeout.unwrap_or_else(|| {
        existing
            .as_ref()
            .map(|e| e.default_timeout)
            .unwrap_or(state.settings.queue.default_timeout_secs)
    });
    let enabled = request
        .enabled
        .unwrap_or_else(|| existing.as_ref().map(|e| e.enabled).unwrap_or(true));

    // rate_limit is range-checked by the validator; omit keeps the existing override.
    let rate_limit = request
        .rate_limit
        .or_else(|| existing.as_ref().and_then(|e| e.rate_limit));

    let settings = merge_queue_settings(
        existing.as_ref().map(|e| &e.settings),
        request.settings.as_ref(),
    );

    let config = sqlx::query_as::<_, QueueConfig>(concat!(
        r#"
        INSERT INTO queue_config (
            id, organization_id, queue_name, max_retries, default_timeout,
            rate_limit, enabled, settings, created_at, updated_at
        )
        VALUES (gen_random_uuid()::TEXT, $1, $2, $3, $4, $5, $6, $7, NOW(), NOW())
        ON CONFLICT (organization_id, queue_name)
        DO UPDATE SET
            max_retries = EXCLUDED.max_retries,
            default_timeout = EXCLUDED.default_timeout,
            rate_limit = EXCLUDED.rate_limit,
            enabled = EXCLUDED.enabled,
            settings = COALESCE(EXCLUDED.settings, queue_config.settings),
            updated_at = NOW()
        RETURNING "#,
        columns!(queue_config)
    ))
    .bind(&ctx.organization_id) // Use authenticated org context
    .bind(&name)
    .bind(max_retries)
    .bind(default_timeout)
    .bind(rate_limit) // Use validated rate_limit
    .bind(enabled)
    .bind(&settings)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(Json(config))
}

/// Whether a queue without a `queue_config` row exists anyway: it holds jobs, or
/// an active schedule targets it.
async fn queue_exists_implicitly(
    conn: &mut sqlx::PgConnection,
    org_id: &str,
    name: &str,
) -> Result<bool, sqlx::Error> {
    let (exists,): (bool,) = sqlx::query_as(
        r#"
        SELECT EXISTS (SELECT 1 FROM jobs WHERE organization_id = $1 AND queue_name = $2)
            OR EXISTS (SELECT 1 FROM schedules
                       WHERE organization_id = $1 AND queue_name = $2 AND is_active = TRUE)
        "#,
    )
    .bind(org_id)
    .bind(name)
    .fetch_one(conn)
    .await?;
    Ok(exists)
}

/// Get queue statistics
///
pub async fn stats(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(name): Path<String>,
) -> AppResult<Json<QueueStats>> {
    // Validate queue name
    validate_queue_name_param(&name)?;
    require_queue_access(&ctx, &name)?;

    // Check both legacy queue_name AND queue_names array for accurate worker count.
    // Jobs that fail for good are dead-lettered (no job is ever 'failed', so the
    // old count was always 0) and dead-lettering sets no completed_at: a
    // dead-lettered row's updated_at is when it was dead-lettered.
    let stats = sqlx::query_as::<_, (i64, i64, i64, i64, i64, Option<f64>, Option<i64>, i64)>(
        r#"
        SELECT 
            COUNT(*) FILTER (WHERE status = 'pending') as pending_jobs,
            COUNT(*) FILTER (WHERE status = 'processing') as processing_jobs,
            COUNT(*) FILTER (WHERE status = 'completed' AND completed_at > NOW() - INTERVAL '24 hours') as completed_24h,
            COUNT(*) FILTER (WHERE status IN ('failed', 'deadletter') AND updated_at > NOW() - INTERVAL '24 hours') as failed_24h,
            COUNT(*) FILTER (WHERE status = 'deadletter') as deadletter_jobs,
            AVG(EXTRACT(EPOCH FROM (completed_at - started_at))::FLOAT8 * 1000) FILTER (WHERE status = 'completed' AND completed_at IS NOT NULL AND started_at IS NOT NULL) as avg_processing_time_ms,
            EXTRACT(EPOCH FROM (NOW() - MIN(created_at) FILTER (WHERE status IN ('pending', 'scheduled'))))::BIGINT as max_job_age_seconds,
            (SELECT COUNT(*) FROM workers WHERE (queue_name = $1 OR $1 = ANY(queue_names)) AND organization_id = $2 AND status = 'healthy') as active_workers
        FROM jobs
        WHERE queue_name = $1 AND organization_id = $2
        "#,
    )
    .bind(&name)
    .bind(&ctx.organization_id)
    .fetch_one(state.db.pool())
    .await?;

    Ok(Json(QueueStats {
        queue_name: name,
        pending_jobs: stats.0,
        processing_jobs: stats.1,
        completed_jobs_24h: stats.2,
        failed_jobs_24h: stats.3,
        deadletter_jobs: stats.4,
        avg_processing_time_ms: stats.5,
        max_job_age_seconds: stats.6,
        active_workers: stats.7,
    }))
}

/// Pause a queue (stops job processing)
///
pub async fn pause(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(name): Path<String>,
    // Optional body: `reason` is the only field and it is optional, so a
    // body-less pause must succeed (a mandatory `Json` extractor 415s on no body).
    body: Option<Json<PauseQueueRequest>>,
) -> AppResult<Json<PauseQueueResponse>> {
    require_queue_access(&ctx, &name)?;
    validate_queue_name_param(&name)?;
    let now = Utc::now();
    let reason = body.and_then(|Json(r)| r.reason);

    // Pausing a queue that does not exist would silently create it (and a config
    // row that dodges the plan's queue cap). Create-and-pause is
    // `PUT /queues/{name}/config` with `{"enabled": false}`, which is cap-checked.
    let (configured,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM queue_config WHERE organization_id = $1 AND queue_name = $2)",
    )
    .bind(&ctx.organization_id)
    .bind(&name)
    .fetch_one(state.db.pool())
    .await?;
    if !configured {
        let mut conn = state.db.pool().acquire().await?;
        if !queue_exists_implicitly(&mut conn, &ctx.organization_id, &name).await? {
            return Err(AppError::NotFound("Queue not found".to_string()));
        }
    }

    // Upsert queue config with enabled=false and paused metadata
    let paused_settings = serde_json::json!({
        "paused": true,
        "paused_at": now.to_rfc3339(),
        "paused_reason": reason.clone()
    });

    let result = sqlx::query(
        r#"
        INSERT INTO queue_config (
            id, organization_id, queue_name, max_retries, default_timeout,
            enabled, settings, created_at, updated_at
        )
        VALUES (gen_random_uuid()::TEXT, $1, $2, $4, $5, false, $3, NOW(), NOW())
        ON CONFLICT (organization_id, queue_name)
        DO UPDATE SET
            enabled = false,
            settings = queue_config.settings || $3,
            updated_at = NOW()
        "#,
    )
    .bind(&ctx.organization_id)
    .bind(&name)
    .bind(&paused_settings)
    // A first config row for an implicit queue keeps the server defaults jobs
    // already get, rather than hard-coded 3 / 300.
    .bind(state.settings.queue.default_max_retries)
    .bind(state.settings.queue.default_timeout_secs)
    .execute(state.db.pool())
    .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::Internal("Failed to pause queue".to_string()));
    }

    // Publish pause notification with org context to prevent cross-tenant leakage
    // Previously published to queue:<name>:control which could be read by any org with same queue name
    if let Some(ref cache) = state.cache {
        let _ = cache
            .publish(
                &format!("org:{}:queue:{}:control", ctx.organization_id, name),
                "paused",
            )
            .await;
    }

    state.outgoing_webhooks.spawn_dispatch(
        ctx.organization_id.clone(),
        "queue.paused".to_string(),
        name.clone(),
        serde_json::json!({
            "queue_name": name,
            "reason": reason,
        }),
    );

    Ok(Json(PauseQueueResponse {
        queue_name: name,
        paused: true,
        paused_at: now,
        reason,
    }))
}

/// Resume a paused queue
///
pub async fn resume(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(name): Path<String>,
) -> AppResult<Json<ResumeQueueResponse>> {
    require_queue_access(&ctx, &name)?;
    // Get current pause state
    let config: Option<(serde_json::Value,)> = sqlx::query_as(
        "SELECT settings FROM queue_config WHERE queue_name = $1 AND organization_id = $2",
    )
    .bind(&name)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?;

    let paused_at = config
        .as_ref()
        .and_then(|(settings,)| settings.get("paused_at"))
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let paused_duration_secs = paused_at
        .map(|at| (Utc::now() - at).num_seconds())
        .unwrap_or(0);

    // Resume queue
    let result = sqlx::query(
        r#"
        UPDATE queue_config
        SET 
            enabled = true,
            settings = settings - 'paused' - 'paused_at' - 'paused_reason',
            updated_at = NOW()
        WHERE queue_name = $1 AND organization_id = $2
        "#,
    )
    .bind(&name)
    .bind(&ctx.organization_id)
    .execute(state.db.pool())
    .await?;

    if result.rows_affected() == 0 {
        // Don't expose queue name in error
        return Err(AppError::NotFound("Queue not found".to_string()));
    }

    // Publish resume notification with org context to prevent cross-tenant leakage
    if let Some(ref cache) = state.cache {
        let _ = cache
            .publish(
                &format!("org:{}:queue:{}:control", ctx.organization_id, name),
                "resumed",
            )
            .await;
    }

    state.outgoing_webhooks.spawn_dispatch(
        ctx.organization_id.clone(),
        "queue.resumed".to_string(),
        name.clone(),
        serde_json::json!({
            "queue_name": name,
            "paused_duration_secs": paused_duration_secs,
        }),
    );

    Ok(Json(ResumeQueueResponse {
        queue_name: name,
        resumed: true,
        paused_duration_secs,
    }))
}

/// Query for `DELETE /queues/{name}`. OpenAPI and the dashboard already send
/// `delete_jobs`; omitting it keeps the historical "config only, must be idle" path.
#[derive(Debug, Default, Deserialize)]
pub struct DeleteQueueQuery {
    #[serde(default)]
    pub delete_jobs: Option<bool>,
}

/// Delete queue configuration
///
pub async fn delete(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(name): Path<String>,
    Query(query): Query<DeleteQueueQuery>,
) -> AppResult<StatusCode> {
    require_queue_access(&ctx, &name)?;

    if query.delete_jobs.unwrap_or(false) {
        let mut tx = state.db.pool().begin().await?;
        lock_resource(&mut tx, &ctx.organization_id, "queues").await?;

        let jobs = sqlx::query("DELETE FROM jobs WHERE queue_name = $1 AND organization_id = $2")
            .bind(&name)
            .bind(&ctx.organization_id)
            .execute(&mut *tx)
            .await?;

        // No FK from dead_letter_queue.job_id → jobs, so those rows would linger.
        sqlx::query("DELETE FROM dead_letter_queue WHERE queue_name = $1 AND organization_id = $2")
            .bind(&name)
            .bind(&ctx.organization_id)
            .execute(&mut *tx)
            .await?;

        let config =
            sqlx::query("DELETE FROM queue_config WHERE queue_name = $1 AND organization_id = $2")
                .bind(&name)
                .bind(&ctx.organization_id)
                .execute(&mut *tx)
                .await?;

        if jobs.rows_affected() == 0 && config.rows_affected() == 0 {
            return Err(AppError::NotFound("Queue not found".to_string()));
        }

        tx.commit().await?;
    } else {
        // Refuse while the queue still has work: pending, processing, or
        // scheduled (a delayed job, or a retry waiting out its backoff since
        // 0.1.126). Deleting the config row under a waiting retry dropped the
        // queue's pause and settings (CORE-6).
        let (pending_count,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM jobs WHERE queue_name = $1 AND organization_id = $2 AND status IN ('pending', 'scheduled', 'processing')"
        )
        .bind(&name)
        .bind(&ctx.organization_id)
        .fetch_one(state.db.pool())
        .await?;

        if pending_count > 0 {
            return Err(AppError::Conflict(format!(
                "Cannot delete queue {} with {} pending, scheduled or processing jobs",
                name, pending_count
            )));
        }

        let result =
            sqlx::query("DELETE FROM queue_config WHERE queue_name = $1 AND organization_id = $2")
                .bind(&name)
                .bind(&ctx.organization_id)
                .execute(state.db.pool())
                .await?;

        if result.rows_affected() == 0 {
            // No config row. If the queue still exists through its (finished) jobs,
            // say how to remove it instead of claiming it does not exist.
            let mut conn = state.db.pool().acquire().await?;
            if queue_exists_implicitly(&mut conn, &ctx.organization_id, &name).await? {
                return Err(AppError::Conflict(
                    "Queue has no configuration to delete; it exists through its jobs or an \
                     active schedule. Delete it with ?delete_jobs=true, which also deletes \
                     its jobs (and remove any schedule that targets it)"
                        .to_string(),
                ));
            }
            // Don't expose queue name in error
            return Err(AppError::NotFound("Queue not found".to_string()));
        }
    }

    // Invalidate cache for deleted queue
    if let Some(ref cache) = state.cache {
        let cache_key = format!("org:{}:queue_config:{}", ctx.organization_id, name);
        if let Err(e) = cache.delete(&cache_key).await {
            tracing::warn!(error = %e, "Failed to invalidate queue config cache");
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

fn merge_queue_settings(
    existing: Option<&serde_json::Value>,
    incoming: Option<&serde_json::Value>,
) -> serde_json::Value {
    match (existing, incoming) {
        (Some(old), Some(new)) => match (old.as_object(), new.as_object()) {
            (Some(old_obj), Some(new_obj)) => {
                let mut merged = old_obj.clone();
                for (k, v) in new_obj {
                    merged.insert(k.clone(), v.clone());
                }
                serde_json::Value::Object(merged)
            }
            _ => new.clone(),
        },
        (None, Some(new)) => new.clone(),
        (Some(old), None) => old.clone(),
        (None, None) => serde_json::json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_queue_stats_serialization() {
        let stats = QueueStats {
            queue_name: "default".to_string(),
            pending_jobs: 10,
            processing_jobs: 5,
            completed_jobs_24h: 100,
            failed_jobs_24h: 2,
            deadletter_jobs: 4,
            avg_processing_time_ms: Some(150.5),
            max_job_age_seconds: Some(30),
            active_workers: 3,
        };

        let json = serde_json::to_string(&stats).unwrap();
        assert!(json.contains("default"));
        assert!(json.contains("pending_jobs"));
    }

    #[test]
    fn merge_queue_settings_keeps_existing_when_omitted() {
        let existing = serde_json::json!({"paused": true, "concurrency": 10});
        let merged = merge_queue_settings(Some(&existing), None);
        assert_eq!(merged["paused"], true);
        assert_eq!(merged["concurrency"], 10);
    }

    #[test]
    fn merge_queue_settings_overlays_incoming_keys() {
        let existing = serde_json::json!({"paused": true, "concurrency": 10});
        let incoming = serde_json::json!({"description": "mail", "concurrency": 4});
        let merged = merge_queue_settings(Some(&existing), Some(&incoming));
        assert_eq!(merged["paused"], true);
        assert_eq!(merged["concurrency"], 4);
        assert_eq!(merged["description"], "mail");
    }

    #[test]
    fn delete_queue_query_omitted_does_not_delete_jobs() {
        let query: DeleteQueueQuery = serde_json::from_str("{}").unwrap();
        assert_ne!(query.delete_jobs, Some(true));
        assert!(!query.delete_jobs.unwrap_or(false));
    }

    #[test]
    fn delete_queue_query_true_deletes_jobs() {
        let query: DeleteQueueQuery = serde_json::from_str(r#"{"delete_jobs":true}"#).unwrap();
        assert_eq!(query.delete_jobs, Some(true));
        assert!(query.delete_jobs.unwrap_or(false));
    }
}
