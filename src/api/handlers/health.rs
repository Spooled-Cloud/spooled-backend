//! Health check handlers

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;

use crate::api::handlers::queues::job_queues_cte;
use crate::api::AppState;
use crate::error::AppResult;
use crate::models::ApiKeyContext;

/// A scheduler that has not finished a loop pass for this long is reported
/// as down. The loop wakes every second; the slowest passes (DB waits of
/// up to the 30 s acquire timeout) stay well below this.
pub const SCHEDULER_STALL_AFTER_SECS: i64 = 120;

/// Liveness of the long-running tasks that share the process with the HTTP
/// API. main.rs installs one instance on the router as an `Extension`; the
/// gRPC server and the scheduler update it and `/health` reports it.
#[derive(Debug, Default)]
pub struct RuntimeHealth {
    grpc_serving: AtomicBool,
    scheduler_running: AtomicBool,
    /// Unix seconds of the scheduler's last loop pass.
    scheduler_last_tick: AtomicI64,
}

impl RuntimeHealth {
    pub fn set_grpc_serving(&self, serving: bool) {
        self.grpc_serving.store(serving, Ordering::Relaxed);
    }

    pub fn grpc_serving(&self) -> bool {
        self.grpc_serving.load(Ordering::Relaxed)
    }

    /// Record one pass of the scheduler loop.
    pub fn scheduler_tick(&self) {
        self.scheduler_last_tick
            .store(Utc::now().timestamp(), Ordering::Relaxed);
        self.scheduler_running.store(true, Ordering::Relaxed);
    }

    /// The scheduler loop has ended (shutdown, error or panic).
    pub fn scheduler_stopped(&self) {
        self.scheduler_running.store(false, Ordering::Relaxed);
    }

    pub fn scheduler_alive(&self) -> bool {
        self.scheduler_alive_at(Utc::now().timestamp())
    }

    fn scheduler_alive_at(&self, now: i64) -> bool {
        self.scheduler_running.load(Ordering::Relaxed)
            && now - self.scheduler_last_tick.load(Ordering::Relaxed) <= SCHEDULER_STALL_AFTER_SECS
    }
}

/// Health check response
///
/// Version field removed from unauthenticated response
/// to prevent information disclosure for reconnaissance
#[derive(Serialize)]
pub struct HealthResponse {
    pub status: String,
    /// Version only shown in authenticated contexts
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub database: bool,
    pub cache: bool,
    /// The gRPC server is accepting calls. Absent when the router runs
    /// without the process's background tasks (router-only tests).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grpc: Option<bool>,
    /// The background scheduler is running and finished a pass recently.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduler: Option<bool>,
}

/// Basic health check endpoint
///
/// No longer exposes server version to unauthenticated users.
/// Version info could be used by attackers to find known vulnerabilities.
///
/// Answers 503 (same body) when the database is down, so `curl -f`
/// healthchecks fail; Redis or a background task being down only degrades
/// service and keeps 200 with the flags in the body.
pub async fn health_check(
    State(state): State<AppState>,
    runtime: Option<Extension<Arc<RuntimeHealth>>>,
) -> (StatusCode, Json<HealthResponse>) {
    let db_healthy = state.db.health_check().await.unwrap_or(false);
    let cache_healthy = if let Some(ref cache) = state.cache {
        cache.health_check().await.unwrap_or(false)
    } else {
        true // Cache is optional
    };
    let grpc = runtime.as_ref().map(|Extension(r)| r.grpc_serving());
    let scheduler = runtime.as_ref().map(|Extension(r)| r.scheduler_alive());

    // A configured Redis that does not answer degrades rate limiting,
    // session revocation and realtime, so report it instead of "healthy";
    // the same goes for a stopped gRPC server or scheduler.
    let healthy = db_healthy && cache_healthy && grpc.unwrap_or(true) && scheduler.unwrap_or(true);
    let code = if db_healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    // Don't expose version to unauthenticated users
    // Version is only shown in dashboard_data which requires authentication
    (
        code,
        Json(HealthResponse {
            status: if healthy { "healthy" } else { "degraded" }.to_string(),
            version: None, // Hidden from unauthenticated endpoint
            database: db_healthy,
            cache: cache_healthy,
            grpc,
            scheduler,
        }),
    )
}

/// Kubernetes liveness probe
pub async fn liveness() -> StatusCode {
    StatusCode::OK
}

/// Kubernetes readiness probe
pub async fn readiness(State(state): State<AppState>) -> StatusCode {
    match state.db.health_check().await {
        Ok(true) => StatusCode::OK,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// Dashboard data response
#[derive(Serialize)]
pub struct DashboardData {
    /// System information
    pub system: SystemInfo,
    /// Job statistics
    pub jobs: JobSummaryStats,
    /// Queue summary
    pub queues: Vec<QueueSummary>,
    /// Worker summary
    pub workers: WorkerSummary,
    /// Recent activity
    pub recent_activity: RecentActivity,
}

/// System information
#[derive(Serialize)]
pub struct SystemInfo {
    pub version: String,
    pub uptime_seconds: u64,
    pub started_at: DateTime<Utc>,
    pub database_status: String,
    pub cache_status: String,
    pub environment: String,
}

/// Job summary statistics
#[derive(Serialize)]
pub struct JobSummaryStats {
    pub total: i64,
    pub pending: i64,
    /// Jobs waiting out a retry backoff (`status = 'scheduled'`). Kept apart
    /// from `pending`: a waiting retry is not claimable yet.
    pub scheduled: i64,
    pub processing: i64,
    pub completed_24h: i64,
    pub failed_24h: i64,
    pub deadletter: i64,
    pub avg_wait_time_ms: Option<f64>,
    pub avg_processing_time_ms: Option<f64>,
}

/// Queue summary
#[derive(Serialize)]
pub struct QueueSummary {
    pub name: String,
    pub pending: i64,
    pub processing: i64,
    pub paused: bool,
}

/// Worker summary
#[derive(Serialize)]
pub struct WorkerSummary {
    pub total: i64,
    pub healthy: i64,
    pub unhealthy: i64,
}

/// Recent activity stats
#[derive(Serialize)]
pub struct RecentActivity {
    pub jobs_created_1h: i64,
    pub jobs_completed_1h: i64,
    pub jobs_failed_1h: i64,
}

/// The job numbers of the dashboard, read by [`JOB_NUMBERS_SQL`].
#[derive(sqlx::FromRow)]
struct JobNumbers {
    total: i64,
    created_1h: i64,
    pending: i64,
    scheduled: i64,
    processing: i64,
    completed_24h: i64,
    completed_1h: i64,
    /// Wait (created to started) and work (started to completed) of the jobs
    /// completed in the last 24 hours.
    avg_wait_ms: Option<f64>,
    avg_processing_ms: Option<f64>,
    deadletter: i64,
    failed_24h: i64,
    failed_1h: i64,
}

/// Each part reads one range of one index: the active jobs (`idx_jobs_active`),
/// the last day of the completed ones (`idx_jobs_finished`), the failed ones
/// (`idx_jobs_dead`) and the last hour of the new ones. Only `total` counts all
/// jobs of the organization; the six statements before this one all did.
const JOB_NUMBERS_SQL: &str = r#"
    SELECT
        (
            SELECT COUNT(*) FROM jobs
            WHERE organization_id = $1 AND queue_in_key_scope(queue_name, $2::TEXT[])
        ) AS total,
        (
            SELECT COUNT(*) FROM jobs
            WHERE organization_id = $1 AND queue_in_key_scope(queue_name, $2::TEXT[])
              AND created_at > NOW() - INTERVAL '1 hour'
        ) AS created_1h,
        active.pending, active.scheduled, active.processing,
        done.completed_24h, done.completed_1h, done.avg_wait_ms, done.avg_processing_ms,
        dead.deadletter, dead.failed_24h, dead.failed_1h
    FROM (
        SELECT
            COUNT(*) FILTER (WHERE status = 'pending') AS pending,
            COUNT(*) FILTER (WHERE status = 'scheduled') AS scheduled,
            COUNT(*) FILTER (WHERE status = 'processing') AS processing
        FROM jobs
        WHERE organization_id = $1 AND queue_in_key_scope(queue_name, $2::TEXT[])
          AND status IN ('pending', 'processing', 'scheduled')
    ) active
    CROSS JOIN (
        SELECT
            COUNT(*) AS completed_24h,
            COUNT(*) FILTER (WHERE completed_at > NOW() - INTERVAL '1 hour') AS completed_1h,
            (AVG(EXTRACT(EPOCH FROM (started_at - created_at)) * 1000)
                FILTER (WHERE started_at IS NOT NULL))::FLOAT8 AS avg_wait_ms,
            (AVG(EXTRACT(EPOCH FROM (completed_at - started_at)) * 1000)
                FILTER (WHERE started_at IS NOT NULL))::FLOAT8 AS avg_processing_ms
        FROM jobs
        WHERE organization_id = $1 AND queue_in_key_scope(queue_name, $2::TEXT[])
          AND status = 'completed'
          AND completed_at > NOW() - INTERVAL '24 hours'
    ) done
    CROSS JOIN (
        SELECT
            COUNT(*) FILTER (WHERE status = 'deadletter') AS deadletter,
            COUNT(*) FILTER (WHERE updated_at > NOW() - INTERVAL '24 hours') AS failed_24h,
            COUNT(*) FILTER (WHERE updated_at > NOW() - INTERVAL '1 hour') AS failed_1h
        FROM jobs
        WHERE organization_id = $1 AND queue_in_key_scope(queue_name, $2::TEXT[])
          AND status IN ('failed', 'deadletter')
    ) dead
"#;

/// Dashboard data endpoint for UI
///
/// Previously leaked data from ALL organizations - critical privacy violation
pub async fn dashboard_data(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
) -> AppResult<Json<DashboardData>> {
    let org_id = &ctx.organization_id;
    let queue_scope = ctx.queue_scope_filter();

    // Get system info
    let db_healthy = state.db.health_check().await.unwrap_or(false);
    let cache_healthy = if let Some(ref cache) = state.cache {
        cache.health_check().await.unwrap_or(false)
    } else {
        true
    };

    // `start_time` is taken when the state is built at boot.
    let uptime = state.start_time.elapsed();
    let system = SystemInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        uptime_seconds: uptime.as_secs(),
        started_at: Utc::now() - chrono::Duration::from_std(uptime).unwrap_or_default(),
        database_status: if db_healthy { "healthy" } else { "unhealthy" }.to_string(),
        cache_status: if cache_healthy {
            "healthy"
        } else {
            "unhealthy"
        }
        .to_string(),
        environment: state.settings.server.environment.to_string(),
    };

    // Job numbers filtered by organization (+ queue scope for restricted keys).
    // A database error is an error: it used to read as a dashboard full of zeros.
    let numbers: JobNumbers = sqlx::query_as(JOB_NUMBERS_SQL)
        .bind(org_id)
        .bind(queue_scope)
        .fetch_one(state.db.pool())
        .await?;
    let jobs = JobSummaryStats {
        total: numbers.total,
        pending: numbers.pending,
        scheduled: numbers.scheduled,
        processing: numbers.processing,
        completed_24h: numbers.completed_24h,
        failed_24h: numbers.failed_24h,
        deadletter: numbers.deadletter,
        avg_wait_time_ms: numbers.avg_wait_ms,
        avg_processing_time_ms: numbers.avg_processing_ms,
    };
    let recent_activity = RecentActivity {
        jobs_created_1h: numbers.created_1h,
        jobs_completed_1h: numbers.completed_1h,
        jobs_failed_1h: numbers.failed_1h,
    };

    // Get queue summary filtered by organization
    // Now includes pause status from queue_config
    // queue_config is the source, so a configured queue with no job rows
    // (paused before the first job, or after retention) is still listed.
    // Implicit queues (jobs and no config row) stay, as GET /queues does.
    // Paused rows sort first so the 20-name cap does not hide them behind
    // queues that still have jobs.
    let queues: Vec<QueueSummary> = sqlx::query_as(concat!(
        job_queues_cte!(),
        r#"
        , listed AS (
            SELECT name, enabled
            FROM (
                SELECT queue_name AS name, enabled
                FROM queue_config
                WHERE organization_id = $1
                UNION ALL
                SELECT queue_name, TRUE
                FROM job_queues
                WHERE queue_name IS NOT NULL
                  AND NOT EXISTS (
                      SELECT 1 FROM queue_config qc
                      WHERE qc.organization_id = $1
                        AND qc.queue_name = job_queues.queue_name
                  )
            ) queues
            WHERE queue_in_key_scope(name, $2::TEXT[])
            ORDER BY enabled ASC, name ASC
            LIMIT 20
        )
        SELECT listed.name, active.pending, active.processing, listed.enabled
        FROM listed
        CROSS JOIN LATERAL (
            SELECT
                COUNT(*) FILTER (WHERE status = 'pending') AS pending,
                COUNT(*) FILTER (WHERE status = 'processing') AS processing
            FROM jobs
            WHERE organization_id = $1
              AND queue_name = listed.name
              AND status IN ('pending', 'processing', 'scheduled')
        ) active
        ORDER BY listed.enabled ASC, listed.name ASC
        "#
    ))
    .bind(org_id)
    .bind(queue_scope)
    .fetch_all(state.db.pool())
    .await?
    .into_iter()
    .map(
        |(name, pending, processing, enabled): (String, i64, i64, bool)| QueueSummary {
            name,
            pending,
            processing,
            paused: !enabled, // Paused = not enabled
        },
    )
    .collect();

    // Get worker summary filtered by organization (+ queue scope: every queue a
    // worker serves must be in the key's scope, as in the worker list)
    let worker_stats: (i64, i64) = if let Some(allowed) = queue_scope {
        sqlx::query_as(
            r#"
            SELECT 
                COUNT(*) as total,
                COUNT(*) FILTER (
                    WHERE status = 'healthy'
                      AND last_heartbeat > NOW() - INTERVAL '2 minutes'
                ) as healthy
            FROM workers
            WHERE organization_id = $1
              AND NOT EXISTS (
                  SELECT 1
                  FROM unnest(
                      CASE WHEN COALESCE(cardinality(queue_names), 0) > 0
                           THEN queue_names ELSE ARRAY[queue_name] END
                  ) AS served(queue)
                  WHERE NOT COALESCE(queue_in_key_scope(served.queue, $2::TEXT[]), FALSE)
              )
            "#,
        )
        .bind(org_id)
        .bind(allowed)
        .fetch_one(state.db.pool())
        .await?
    } else {
        sqlx::query_as(
            r#"
            SELECT 
                COUNT(*) as total,
                COUNT(*) FILTER (
                    WHERE status = 'healthy'
                      AND last_heartbeat > NOW() - INTERVAL '2 minutes'
                ) as healthy
            FROM workers
            WHERE organization_id = $1
            "#,
        )
        .bind(org_id)
        .fetch_one(state.db.pool())
        .await?
    };

    let workers = WorkerSummary {
        total: worker_stats.0,
        healthy: worker_stats.1,
        unhealthy: worker_stats.0 - worker_stats.1,
    };

    Ok(Json(DashboardData {
        system,
        jobs,
        queues,
        workers,
        recent_activity,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Updated test to use correct struct with Option<String> version
    #[test]
    fn test_health_response_serialization() {
        let response = HealthResponse {
            status: "healthy".to_string(),
            version: Some("0.1.0".to_string()), // Now Option<String>
            database: true,
            cache: true,
            grpc: None,
            scheduler: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("healthy"));
        assert!(json.contains("database"));
    }

    /// Test that version is omitted when None
    #[test]
    fn test_health_response_without_version() {
        let response = HealthResponse {
            status: "healthy".to_string(),
            version: None,
            database: true,
            cache: true,
            grpc: None,
            scheduler: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("healthy"));
        assert!(!json.contains("version")); // Should be omitted
        assert!(!json.contains("grpc") && !json.contains("scheduler"));
    }

    #[test]
    fn scheduler_counts_as_down_once_its_loop_stalls_or_stops() {
        let runtime = RuntimeHealth::default();
        let now = Utc::now().timestamp();
        assert!(!runtime.scheduler_alive_at(now), "never started");

        runtime.scheduler_tick();
        assert!(runtime.scheduler_alive_at(now));
        assert!(runtime.scheduler_alive_at(now + SCHEDULER_STALL_AFTER_SECS));
        assert!(
            !runtime.scheduler_alive_at(now + SCHEDULER_STALL_AFTER_SECS + 2),
            "no pass for longer than the stall limit"
        );

        runtime.scheduler_stopped();
        assert!(!runtime.scheduler_alive_at(now));
    }
}
