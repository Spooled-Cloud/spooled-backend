//! Worker handlers

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::api::handlers::jobs::{paged, split_page};
use crate::api::middleware::limits::{
    check_resource_limit_conn, lock_resource, resource_room_conn,
};
use crate::api::middleware::ValidatedJson;
use crate::api::AppState;
use crate::error::{AppError, AppResult};
use crate::models::{
    columns, is_claimable_queue_name, ApiKeyContext, RegisterWorkerRequest, RegisterWorkerResponse,
    Worker, WorkerHeartbeatRequest, WorkerResponse, WorkerSummary, WORKER_ID_UNAVAILABLE,
};

/// Maximum workers per page
const MAX_WORKERS_PER_PAGE: i64 = 100;

fn effective_worker_queues(worker: &Worker) -> Vec<String> {
    if worker.queue_names.is_empty() {
        vec![worker.queue_name.clone()]
    } else {
        worker.queue_names.clone()
    }
}

fn ensure_worker_in_scope(ctx: &ApiKeyContext, worker: &Worker) -> AppResult<()> {
    let queues = effective_worker_queues(worker);
    if ctx.can_access_all_queues(&queues) {
        Ok(())
    } else {
        Err(AppError::NotFound("Worker not found".to_string()))
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ListWorkersQuery {
    /// At most, and by default, 100.
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// List the workers whose queues the key may use. The `X-Has-More` header says
/// whether another page follows.
///
/// Those that report come first, the newest registration before the others, then the
/// silent ones by their last heartbeat. Ordered by the heartbeat alone, every worker
/// changed its place all the time, and pages repeated some and left others out.
pub async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Query(query): Query<ListWorkersQuery>,
) -> AppResult<impl IntoResponse> {
    let limit = query
        .limit
        .unwrap_or(MAX_WORKERS_PER_PAGE)
        .clamp(1, MAX_WORKERS_PER_PAGE);
    // Every queue a worker serves (`queue_names`, else `queue_name`) must be in the
    // key's scope, `prefix.*` entries included: the SQL form of
    // `ensure_worker_in_scope`.
    let workers: Vec<Worker> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(workers),
        r#"
        FROM workers
        WHERE organization_id = $1
          AND ($2::TEXT[] IS NULL OR NOT EXISTS (
              SELECT 1
              FROM unnest(
                  CASE WHEN COALESCE(cardinality(queue_names), 0) > 0
                       THEN queue_names ELSE ARRAY[queue_name] END
              ) AS served(queue)
              WHERE NOT COALESCE(queue_in_key_scope(served.queue, $2::TEXT[]), FALSE)
          ))
        ORDER BY
            last_heartbeat > NOW() - INTERVAL '2 minutes' DESC,
            CASE WHEN last_heartbeat > NOW() - INTERVAL '2 minutes'
                 THEN created_at ELSE last_heartbeat END DESC,
            id
        LIMIT $3 OFFSET $4
        "#
    ))
    .bind(&ctx.organization_id)
    .bind(ctx.queue_scope_filter())
    .bind(limit + 1)
    .bind(query.offset.unwrap_or(0).max(0))
    .fetch_all(state.db.pool())
    .await?;
    let (workers, has_more) = split_page(workers, limit);

    let summaries: Vec<WorkerSummary> = workers.into_iter().map(Into::into).collect();
    Ok(paged(summaries, has_more))
}

/// The answer when a caller-supplied worker id names a worker the key cannot
/// take (see [`WORKER_ID_UNAVAILABLE`]; gRPC `Register` gives the same text).
fn worker_id_unavailable() -> AppError {
    AppError::Conflict(WORKER_ID_UNAVAILABLE.to_string())
}

/// Register a new worker
///
/// Now uses authenticated organization context
/// Now validates queue exists and API key has permission for queue
pub async fn register(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    ValidatedJson(request): ValidatedJson<RegisterWorkerRequest>,
) -> AppResult<(StatusCode, Json<RegisterWorkerResponse>)> {
    // Claim will not lease a name that starts with '.' or '-' or is outside
    // 1-100 characters. Registering for one left a worker that could never be
    // given a job. The request type checks the same rule; this is the backstop
    // for a caller that built the value in process.
    if !is_claimable_queue_name(&request.queue_name) {
        return Err(AppError::Validation(
            "Queue name contains invalid characters".to_string(),
        ));
    }

    // Check if API key has permission for this queue
    // Empty queues list means all queues allowed, otherwise must be in list
    if !ctx.can_access_queue(&request.queue_name) {
        return Err(AppError::Authorization(format!(
            "API key does not have permission for queue '{}'",
            request.queue_name
        )));
    }

    // Check if queue config exists for this org (optional - queue can be auto-created)
    let queue_exists: Option<(i64,)> = sqlx::query_as(
        "SELECT COUNT(*) FROM queue_config WHERE organization_id = $1 AND queue_name = $2",
    )
    .bind(&ctx.organization_id)
    .bind(&request.queue_name)
    .fetch_optional(state.db.pool())
    .await?;

    // Log warning if queue doesn't exist (but allow registration - queue will be auto-created)
    if queue_exists.map(|(c,)| c).unwrap_or(0) == 0 {
        tracing::warn!(
            queue_name = %request.queue_name,
            org_id = %ctx.organization_id,
            "Worker registering for queue that doesn't have explicit config - will use defaults"
        );
    }

    // A caller-supplied id makes this a true upsert, so a restarting worker
    // reclaims its row instead of leaking a new one that occupies the plan's
    // worker cap until the stale-worker reaper catches it.
    let worker_id = request
        .worker_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    // Enforce the workers cap atomically under an advisory lock so concurrent
    // registrations for this org cannot overshoot the plan limit.
    let mut tx = state.db.pool().begin().await?;
    lock_resource(&mut tx, &ctx.organization_id, "workers").await?;

    // A queue-scoped key must not take over a worker of its org that serves a
    // queue outside its scope: the upsert would move that row into the key's
    // queues. Locked, and read under the advisory lock every registration of
    // this org takes, so the row cannot change before the upsert.
    if !ctx.is_unrestricted() {
        let existing = sqlx::query_as::<_, Worker>(concat!(
            "SELECT ",
            columns!(workers),
            " FROM workers WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1 FOR UPDATE"
        ))
        .bind(&worker_id)
        .bind(&ctx.organization_id)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_some_and(|w| !ctx.can_access_all_queues(&effective_worker_queues(&w))) {
            return Err(worker_id_unavailable());
        }
    }

    // Re-registering an id this org already owns adds no worker, so it must not
    // be charged against the cap — otherwise a worker at the limit could not
    // restart. Counted inside the advisory lock so the answer cannot change
    // between here and the upsert, and by the same rule as the cap's count
    // (which includes live draining workers).
    let already_registered: Option<(i64,)> = sqlx::query_as(
        "SELECT COUNT(*) FROM workers WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1 AND worker_counts_toward_cap(status, last_heartbeat)",
    )
    .bind(&worker_id)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await?;
    let adding = if already_registered.map(|(c,)| c).unwrap_or(0) > 0 {
        0
    } else {
        1
    };

    if let Err(response) =
        check_resource_limit_conn(&mut tx, &ctx.organization_id, "workers", adding).await
    {
        return Err(AppError::LimitExceeded(Box::new(response)));
    }

    let row = WorkerRow {
        org_id: &ctx.organization_id,
        worker_id: &worker_id,
        queue_name: &request.queue_name,
        hostname: &request.hostname,
        worker_type: request.worker_type.as_deref(),
        version: request.version.as_deref(),
        max_concurrent_jobs: request.max_concurrency.unwrap_or(5),
        metadata: &request.metadata.unwrap_or(serde_json::json!({})),
    };
    store_worker(&mut tx, row).await?;

    tx.commit().await?;

    // Only a NEW worker moves the gauges. Registration is an upsert now, so a
    // restart re-registering its stable id would otherwise increment on every
    // restart while `deregister` decrements once — the exact drift B-09 fixed
    // from the other direction. `adding` already encodes "did this add a row".
    if adding > 0 {
        state.metrics.workers_active.inc();
        state.metrics.workers_healthy.inc();
    }

    state.announcer().worker_registered(
        &ctx.organization_id,
        &worker_id,
        &request.queue_name,
        &request.hostname,
    );

    Ok((
        StatusCode::CREATED,
        Json(RegisterWorkerResponse {
            id: worker_id,
            queue_name: request.queue_name,
            lease_duration_secs: state.settings.worker.lease_duration_secs,
            heartbeat_interval_secs: state.settings.worker.heartbeat_interval_secs,
        }),
    ))
}

/// Get a worker by ID
///
/// Now returns generic error without exposing worker ID
pub async fn get(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> AppResult<Json<WorkerResponse>> {
    let worker = sqlx::query_as::<_, Worker>(concat!(
        "SELECT ",
        columns!(workers),
        " FROM workers WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    // Don't expose worker ID in error message
    .ok_or_else(|| AppError::NotFound("Worker not found".to_string()))?;

    ensure_worker_in_scope(&ctx, &worker)?;

    Ok(Json(worker.into()))
}

/// A registration, over REST or gRPC.
#[derive(Clone, Copy)]
pub(crate) struct WorkerRow<'a> {
    pub org_id: &'a str,
    pub worker_id: &'a str,
    pub queue_name: &'a str,
    pub hostname: &'a str,
    pub worker_type: Option<&'a str>,
    pub version: Option<&'a str>,
    pub max_concurrent_jobs: i32,
    pub metadata: &'a serde_json::Value,
}

/// Add a worker, or take back the one the organization registered with this id:
/// a restarted process may serve another queue or run with another concurrency.
///
/// The caller holds the organization's lock on workers.
pub(crate) async fn store_worker(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker: WorkerRow<'_>,
) -> Result<(), sqlx::Error> {
    let mut tries = 0;
    loop {
        tries += 1;
        let mut attempt = sqlx::Connection::begin(&mut **tx).await?;
        // `id` names the row across all organizations: the worker's id where that is
        // free, else with the organization before it (`own_worker_id`).
        let stored = sqlx::query(
            r#"
            INSERT INTO workers (
                id, organization_id, queue_name, queue_names, hostname,
                worker_type, version, max_concurrent_jobs, metadata, status,
                last_heartbeat, current_job_count, created_at, updated_at
            )
            SELECT
                CASE WHEN EXISTS (SELECT 1 FROM workers WHERE id = $1 AND organization_id <> $2)
                     THEN $2 || '/' || $1 ELSE $1 END,
                $2, $3, ARRAY[$3], $4, $5, $6, $7, $8, 'healthy', NOW(), 0, NOW(), NOW()
            ON CONFLICT (organization_id, own_worker_id(organization_id, id)) DO UPDATE SET
                queue_name = EXCLUDED.queue_name,
                queue_names = EXCLUDED.queue_names,
                hostname = EXCLUDED.hostname,
                worker_type = EXCLUDED.worker_type,
                version = EXCLUDED.version,
                max_concurrent_jobs = EXCLUDED.max_concurrent_jobs,
                metadata = EXCLUDED.metadata,
                status = 'healthy',
                last_heartbeat = NOW(),
                updated_at = NOW()
            "#,
        )
        .bind(worker.worker_id)
        .bind(worker.org_id)
        .bind(worker.queue_name)
        .bind(worker.hostname)
        .bind(worker.worker_type)
        .bind(worker.version)
        .bind(worker.max_concurrent_jobs)
        .bind(worker.metadata)
        .execute(&mut *attempt)
        .await;
        match stored {
            Ok(_) => return attempt.commit().await,
            // Another organization took the id as its row's name meanwhile; the
            // next try sees that row.
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() && tries < 3 => {
                attempt.rollback().await?;
            }
            Err(e) => return Err(e),
        }
    }
}

/// A worker's heartbeat, over REST or gRPC.
pub(crate) struct WorkerBeat<'a> {
    pub org_id: &'a str,
    pub worker_id: &'a str,
    /// `None` keeps the stored status, except that `offline` becomes `healthy`.
    pub status: Option<&'a str>,
    /// Over gRPC only a new registration ends a drain.
    pub keeps_draining: bool,
    pub current_jobs: i32,
    /// `None` keeps the stored metadata.
    pub metadata: Option<serde_json::Value>,
}

/// Store a heartbeat and return the worker's status after it; `None`: there is no
/// such worker.
///
/// A worker that was offline takes a place under the plan's limit again, as with
/// a registration. Without a free one it stays offline and is not refused: it
/// may go on working (a claim asks for no registration), and installed workers
/// can do nothing with an error here.
pub(crate) async fn record_worker_beat(
    pool: &sqlx::PgPool,
    beat: WorkerBeat<'_>,
) -> AppResult<Option<String>> {
    let update = |fits: bool, only_counted: bool| {
        sqlx::query_scalar::<_, String>(
            r#"
            UPDATE workers
            SET
                last_heartbeat = NOW(),
                current_job_count = $3,
                status = CASE
                    WHEN NOT $6 THEN 'offline'
                    WHEN $5 AND status = 'draining' THEN 'draining'
                    WHEN $4::TEXT IS NOT NULL THEN $4
                    WHEN status = 'offline' THEN 'healthy'
                    ELSE status
                END,
                metadata = COALESCE($7, metadata),
                updated_at = NOW()
            WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1
              AND (NOT $8 OR worker_counts_toward_cap(status, last_heartbeat))
            RETURNING status
            "#,
        )
        .bind(beat.worker_id)
        .bind(beat.org_id)
        .bind(beat.current_jobs)
        .bind(beat.status)
        .bind(beat.keeps_draining)
        .bind(fits)
        .bind(beat.metadata.clone())
        .bind(only_counted)
    };
    let signs_off = beat.status == Some("offline");
    if let Some(status) = update(true, !signs_off).fetch_optional(pool).await? {
        return Ok(Some(status));
    }
    if signs_off {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    lock_resource(&mut tx, beat.org_id, "workers").await?;
    let room = resource_room_conn(&mut tx, beat.org_id, "workers")
        .await
        .map_err(|response| AppError::LimitExceeded(Box::new(response)))?;
    let status = update(room != Some(0), false)
        .fetch_optional(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(status)
}

/// Send worker heartbeat. The request type checks the status.
pub async fn heartbeat(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
    ValidatedJson(request): ValidatedJson<WorkerHeartbeatRequest>,
) -> AppResult<StatusCode> {
    let worker = sqlx::query_as::<_, Worker>(concat!(
        "SELECT ",
        columns!(workers),
        " FROM workers WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| AppError::NotFound("Worker not found".to_string()))?;
    ensure_worker_in_scope(&ctx, &worker)?;

    let beat = WorkerBeat {
        org_id: &ctx.organization_id,
        worker_id: &id,
        status: request.status.as_deref(),
        keeps_draining: false,
        current_jobs: request.current_jobs,
        metadata: request.metadata,
    };
    // Don't expose worker ID in error message
    let status = record_worker_beat(state.db.pool(), beat)
        .await?
        .ok_or_else(|| AppError::NotFound("Worker not found".to_string()))?;
    if status != worker.status {
        state
            .announcer()
            .worker_status(&ctx.organization_id, &id, &worker.queue_name, &status);
    }

    Ok(StatusCode::OK)
}

/// Deregister a worker
///
pub async fn deregister(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    // Get worker's current status before updating (with org check)
    let worker = sqlx::query_as::<_, Worker>(concat!(
        "SELECT ",
        columns!(workers),
        " FROM workers WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| AppError::NotFound("Worker not found".to_string()))?;
    ensure_worker_in_scope(&ctx, &worker)?;
    let previous_status = worker.status;

    // Expired leases only. A live lease is still being worked; releasing it
    // lets another worker claim the job while this handler is in flight.
    let released = crate::queue::release_jobs_for_deregistered_worker(
        state.db.pool(),
        &id,
        &ctx.organization_id,
    )
    .await?;
    let announce = state.announcer();
    for job in &released {
        announce.job_released(job);
    }

    // Mark worker as offline (with org isolation)
    sqlx::query(
        "UPDATE workers SET status = 'offline' WHERE organization_id = $2 AND own_worker_id(organization_id, id) = $1",
    )
    .bind(&id)
    .bind(&ctx.organization_id)
    .execute(state.db.pool())
    .await?;

    // Deregistering an already-offline worker is a no-op for the gauges: this
    // endpoint is idempotent from a client's perspective (a second DELETE also
    // returns 204), so an unguarded decrement drifted `workers_active` negative
    // and it never recovered until process restart.
    if previous_status != "offline" {
        state.metrics.workers_active.dec();
    }
    if previous_status == "healthy" {
        state.metrics.workers_healthy.dec();
    }

    announce.worker_deregistered(&ctx.organization_id, &id, &worker.queue_name);

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use validator::Validate;

    #[test]
    fn test_register_response_serialization() {
        let response = RegisterWorkerResponse {
            id: "worker-1".to_string(),
            queue_name: "default".to_string(),
            lease_duration_secs: 30,
            heartbeat_interval_secs: 10,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("worker-1"));
        assert!(json.contains("default"));
        assert!(json.contains("\"lease_duration_secs\":30"));
        assert!(json.contains("\"heartbeat_interval_secs\":10"));
    }

    #[test]
    fn test_register_worker_request_validation() {
        // Valid request
        let valid = RegisterWorkerRequest {
            worker_id: None,
            queue_name: "emails".to_string(),
            hostname: "worker-host-1".to_string(),
            worker_type: Some("http".to_string()),
            max_concurrency: Some(10),
            metadata: None,
            version: Some("1.0.0".to_string()),
        };
        assert!(valid.validate().is_ok());

        // Queue name too short
        let short_queue = RegisterWorkerRequest {
            worker_id: None,
            queue_name: "".to_string(),
            hostname: "host".to_string(),
            worker_type: Some("http".to_string()),
            max_concurrency: Some(10),
            metadata: None,
            version: None,
        };
        assert!(short_queue.validate().is_err());

        // Hostname too short
        let short_host = RegisterWorkerRequest {
            worker_id: None,
            queue_name: "default".to_string(),
            hostname: "".to_string(),
            worker_type: Some("http".to_string()),
            max_concurrency: Some(10),
            metadata: None,
            version: None,
        };
        assert!(short_host.validate().is_err());
    }

    #[test]
    fn test_worker_heartbeat_request_deserialization() {
        let json = r#"{"status":"healthy","current_jobs":5}"#;
        let request: WorkerHeartbeatRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.status.as_deref(), Some("healthy"));
        assert_eq!(request.current_jobs, 5);
    }

    #[test]
    fn test_worker_heartbeat_request_defaults() {
        let json = r#"{"current_jobs":0}"#;
        let request: WorkerHeartbeatRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.status, None);
        assert_eq!(request.current_jobs, 0);
    }

    #[test]
    fn test_worker_summary_serialization() {
        let summary = WorkerSummary {
            id: "worker-abc123".to_string(),
            queue_name: "default".to_string(),
            hostname: "worker-host".to_string(),
            status: "healthy".to_string(),
            current_jobs: 3,
            max_concurrency: 10,
            last_heartbeat: Utc::now(),
            jobs_processed: 12,
            jobs_failed: 1,
        };

        let json = serde_json::to_string(&summary).unwrap();
        assert!(json.contains("\"jobs_processed\":12"));
        assert!(json.contains("\"jobs_failed\":1"));
        assert!(json.contains("worker-abc123"));
        assert!(json.contains("\"status\":\"healthy\""));
        assert!(json.contains("\"current_jobs\":3"));
    }

    #[test]
    fn test_max_workers_per_page_constant() {
        assert_eq!(MAX_WORKERS_PER_PAGE, 100);
    }

    #[test]
    fn test_queue_name_validation_in_register() {
        // Valid queue names
        assert!("default"
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.'));
        assert!("my-queue"
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.'));
        assert!("my_queue"
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.'));
        assert!("queue.v2"
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.'));

        // Invalid queue names
        assert!(!"my queue"
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.'));
        assert!(!"my@queue"
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.'));
    }
}
