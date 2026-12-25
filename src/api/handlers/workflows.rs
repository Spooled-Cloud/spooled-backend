//! Workflow API handlers
//!
//! Handlers for managing job workflows and dependencies.

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use std::collections::HashMap;
use tracing::{info, warn};

use crate::{
    announce::{ChangedJob, JobSource, NewJob, REASON_WORKFLOW_CANCELLED},
    api::{
        handlers::jobs::{paged, split_page},
        middleware::{
            limits::{
                check_job_limits, check_new_queue_limit_conn, check_payload_size,
                check_resource_limit_conn, daily_jobs_limit, lock_resource, queue_name_exists,
                refund_daily_jobs, try_increment_daily_jobs,
            },
            ValidatedJson,
        },
        AppState,
    },
    db::repeat_on_conflict,
    error::{AppError, AppResult},
    models::{
        columns, AddDependenciesRequest, AddDependenciesResponse, ApiKeyContext,
        CreateWorkflowRequest, CreateWorkflowResponse, DependencyInfo, Job, JobErrorResponse,
        JobWithDependencies, Workflow, WorkflowDependencyResponse, WorkflowDetailResponse,
        WorkflowJobMapping, WorkflowJobResponse, WorkflowProgress, WorkflowResponse,
        WorkflowStatus, DEPENDENCY_CANCEL_REASONS,
    },
    outgoing_webhooks::events,
    queue::settle,
};

/// Whether a key sees the workflow `w`; `$scope` is the parameter with its
/// queues, NULL for all. It must be allowed every queue the workflow uses or has
/// used, and one at least: without the last part every scoped key saw a workflow
/// whose jobs were gone, and could cancel it.
macro_rules! workflow_visible {
    ($scope:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM jobs j WHERE j.workflow_id = w.id \
                           AND NOT queue_in_key_scope(j.queue_name, ",
            $scope,
            "::TEXT[])) \
             AND NOT EXISTS (SELECT 1 FROM workflow_lost_steps l WHERE l.workflow_id = w.id \
                               AND NOT queue_in_key_scope(l.queue_name, ",
            $scope,
            "::TEXT[])) \
             AND (",
            $scope,
            "::TEXT[] IS NULL \
                  OR EXISTS (SELECT 1 FROM jobs j WHERE j.workflow_id = w.id) \
                  OR EXISTS (SELECT 1 FROM workflow_lost_steps l WHERE l.workflow_id = w.id))"
        )
    };
}

async fn require_workflow_access<'e, E>(
    executor: E,
    ctx: &ApiKeyContext,
    workflow_id: &str,
) -> AppResult<()>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let visible: bool = sqlx::query_scalar(concat!(
        "SELECT EXISTS(SELECT 1 FROM workflows w WHERE w.id = $1 AND w.organization_id = $2 AND ",
        workflow_visible!("$3"),
        ")"
    ))
    .bind(workflow_id)
    .bind(&ctx.organization_id)
    .bind(ctx.queue_scope_filter())
    .fetch_one(executor)
    .await?;

    if visible {
        Ok(())
    } else {
        Err(AppError::NotFound("Workflow not found".to_string()))
    }
}

/// List workflows for organization, newest first. The `X-Has-More` header says
/// whether another page follows.
pub async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Query(query): Query<ListWorkflowsQuery>,
) -> AppResult<impl IntoResponse> {
    let status = query.status_filter()?;
    let limit = query.safe_limit();
    let offset = query.offset.unwrap_or(0).max(0);

    let workflows: Vec<Workflow> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(workflows),
        " FROM workflows w WHERE w.organization_id = $1 AND ($2::TEXT IS NULL OR w.status = $2) AND ",
        workflow_visible!("$5"),
        " ORDER BY w.created_at DESC, w.id DESC LIMIT $3 OFFSET $4"
    ))
    .bind(&ctx.organization_id)
    .bind(status)
    .bind(limit + 1)
    .bind(offset)
    .bind(ctx.queue_scope_filter())
    .fetch_all(state.db.pool())
    .await?;
    let (workflows, has_more) = split_page(workflows, limit);
    let workflows: Vec<WorkflowResponse> = workflows.into_iter().map(Into::into).collect();
    Ok(paged(workflows, has_more))
}

/// Get a single workflow with jobs and dependencies
///
pub async fn get(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(workflow_id): Path<String>,
) -> AppResult<Json<WorkflowDetailResponse>> {
    require_workflow_access(state.db.pool(), &ctx, &workflow_id).await?;

    // Fetch the workflow
    let workflow: Workflow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(workflows),
        " FROM workflows WHERE id = $1 AND organization_id = $2"
    ))
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Workflow {} not found", workflow_id)))?;

    // Fetch all jobs belonging to this workflow
    let jobs: Vec<Job> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(jobs),
        r#"
        FROM jobs
        WHERE workflow_id = $1 AND organization_id = $2
        ORDER BY workflow_step ASC, created_at ASC, id ASC
        "#
    ))
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .fetch_all(state.db.pool())
    .await?;

    // Fetch all dependencies for jobs in this workflow
    let job_ids: Vec<String> = jobs.iter().map(|j| j.id.clone()).collect();
    let dependencies: Vec<WorkflowDependencyRow> = if !job_ids.is_empty() {
        sqlx::query_as(
            r#"
            SELECT jd.depends_on_job_id as parent_job_id, jd.job_id as child_job_id, jd.dependency_type
            FROM job_dependencies jd
            WHERE jd.job_id = ANY($1)
            "#,
        )
        .bind(&job_ids)
        .fetch_all(state.db.pool())
        .await?
    } else {
        vec![]
    };

    // Calculate progress
    let mut pending = 0;
    let mut processing = 0;
    let mut completed = 0;
    let mut failed = 0;
    let mut cancelled = 0;
    for job in &jobs {
        match job.status.as_str() {
            "pending" | "scheduled" => pending += 1,
            "processing" => processing += 1,
            "completed" => completed += 1,
            // `failed` matches workflows.failed_jobs and the progress trigger
            // (failed and deadletter only). A cancelled step is not a failure.
            "failed" | "deadletter" => failed += 1,
            "cancelled" => cancelled += 1,
            _ => pending += 1,
        }
    }

    // Steps that were deleted are not listed any more, but they still count.
    let lost: Vec<(String, i64)> = sqlx::query_as(
        "SELECT outcome, COUNT(*) FROM workflow_lost_steps WHERE workflow_id = $1 GROUP BY outcome",
    )
    .bind(&workflow_id)
    .fetch_all(state.db.pool())
    .await?;
    for (outcome, steps) in lost {
        let steps = steps as i32;
        match outcome.as_str() {
            "completed" => completed += steps,
            "failed" => failed += steps,
            _ => cancelled += steps,
        }
    }

    // The step key each job was created for (NULL for workflows created before
    // the key was stored).
    let keys: std::collections::HashMap<String, String> = if !job_ids.is_empty() {
        sqlx::query_as::<_, (String, String)>(
            "SELECT id, workflow_job_key FROM jobs \
             WHERE id = ANY($1) AND organization_id = $2 AND workflow_job_key IS NOT NULL",
        )
        .bind(&job_ids)
        .bind(&ctx.organization_id)
        .fetch_all(state.db.pool())
        .await?
        .into_iter()
        .collect()
    } else {
        std::collections::HashMap::new()
    };

    // Convert jobs to response format
    let job_responses: Vec<WorkflowJobResponse> = jobs
        .into_iter()
        .map(|job| {
            let key = keys.get(&job.id).cloned();
            WorkflowJobResponse {
                key,
                ..workflow_job_response(job)
            }
        })
        .collect();

    // Convert dependencies to response format
    let dependency_responses: Vec<WorkflowDependencyResponse> = dependencies
        .into_iter()
        .map(|d| WorkflowDependencyResponse {
            parent_job_id: d.parent_job_id,
            child_job_id: d.child_job_id,
            dependency_type: d.dependency_type,
        })
        .collect();

    let response = WorkflowDetailResponse {
        id: workflow.id,
        organization_id: workflow.organization_id,
        name: workflow.name,
        description: workflow.description,
        status: workflow.status,
        jobs: job_responses,
        dependencies: dependency_responses,
        progress: WorkflowProgress {
            total: workflow.total_jobs,
            completed,
            failed,
            pending,
            processing,
            cancelled,
        },
        created_at: workflow.created_at,
        started_at: workflow.started_at,
        completed_at: workflow.completed_at,
        metadata: workflow.metadata,
    };

    Ok(Json(response))
}

/// A workflow job as `GET /workflows/{id}` returns it.
///
/// The jobs table has no job_type column: the type is the payload's `job_type`
/// (what the dashboard and SDKs put there, and what job lists read), falling
/// back to the old generic `"job"` when the payload has none. A failed or
/// dead-lettered row is not touched after it fails, so its `updated_at` is the
/// failure time. Retries always back off exponentially.
fn workflow_job_response(job: Job) -> WorkflowJobResponse {
    let error = job.last_error.as_ref().map(|msg| JobErrorResponse {
        error_type: "JobError".to_string(),
        message: msg.clone(),
        stack: None,
    });
    let job_type = job
        .payload
        .get("job_type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("job")
        .to_string();
    let failed_at =
        matches!(job.status.as_str(), "failed" | "deadletter").then_some(job.updated_at);

    WorkflowJobResponse {
        key: None,
        id: job.id,
        organization_id: job.organization_id,
        queue: job.queue_name,
        job_type,
        payload: job.payload,
        status: job.status,
        priority: job.priority,
        attempt: job.retry_count,
        max_retries: job.max_retries,
        backoff_type: "exponential".to_string(),
        timeout_ms: Some((job.timeout_seconds * 1000) as i64),
        created_at: job.created_at,
        scheduled_at: job.scheduled_at,
        started_at: job.started_at,
        completed_at: job.completed_at,
        failed_at,
        next_retry_at: None, // would need to calculate from retry logic
        result: job.result,
        error,
        metadata: job.tags,
        workflow_id: job.workflow_id,
        parent_job_id: job.parent_job_id,
    }
}

/// Helper struct for fetching dependencies
#[derive(Debug)]
struct WorkflowDependencyRow {
    parent_job_id: String,
    child_job_id: String,
    dependency_type: String,
}

impl<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> for WorkflowDependencyRow {
    fn from_row(row: &'r sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        Ok(WorkflowDependencyRow {
            parent_job_id: row.try_get("parent_job_id")?,
            child_job_id: row.try_get("child_job_id")?,
            dependency_type: row.try_get("dependency_type")?,
        })
    }
}

/// Create a new workflow
///
/// Now uses organization context from authentication
/// SECURITY: Enforces plan limits before creating workflow jobs
pub async fn create(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    ValidatedJson(request): ValidatedJson<CreateWorkflowRequest>,
) -> AppResult<Json<CreateWorkflowResponse>> {
    settle::to_the_end(create_workflow(state, ctx, request)).await
}

/// [`create`], from the quota to the announcement.
async fn create_workflow(
    state: AppState,
    ctx: ApiKeyContext,
    request: CreateWorkflowRequest,
) -> AppResult<Json<CreateWorkflowResponse>> {
    let workflow_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now();

    // (The authoritative workflows-count check runs inside the transaction below
    // under an advisory lock so concurrent creates can't overshoot the cap.)

    // Check job limits (daily + active) before creating workflow jobs
    let job_count = request.jobs.len() as u64;
    if let Err(response) = check_job_limits(state.db.pool(), &ctx.organization_id, job_count).await
    {
        return Err(AppError::LimitExceeded(Box::new(response)));
    }

    // Enforce plan payload size for workflow jobs too (plan overrides + custom_limits),
    // AND queue scope: a workflow is an indirect enqueue, so a restricted key must not
    // be able to place a job into a queue outside its scope via a workflow job.
    let mut max_payload_size: usize = 0;
    for job_def in &request.jobs {
        crate::api::handlers::require_queue_access(&ctx, &job_def.queue_name)?;
        let payload_json = serde_json::to_string(&job_def.payload).unwrap_or_default();
        max_payload_size = max_payload_size.max(payload_json.len());
    }
    if let Err(response) =
        check_payload_size(state.db.pool(), &ctx.organization_id, max_payload_size).await
    {
        return Err(AppError::LimitExceeded(Box::new(response)));
    }

    // Validate dependencies (check for cycles and missing references)
    let job_keys: std::collections::HashSet<&str> =
        request.jobs.iter().map(|j| j.key.as_str()).collect();
    for job_def in &request.jobs {
        let mut seen = std::collections::HashSet::new();
        for dep_key in &job_def.depends_on {
            if !job_keys.contains(dep_key.as_str()) {
                return Err(AppError::BadRequest(format!(
                    "Job '{}' depends on unknown job '{}'",
                    job_def.key, dep_key
                )));
            }
            // A repeated key is a second identical edge: it used to reach the
            // unique edge constraint mid-transaction and answer 500.
            if !seen.insert(dep_key.as_str()) {
                return Err(AppError::BadRequest(format!(
                    "Job '{}' lists dependency '{}' more than once",
                    job_def.key, dep_key
                )));
            }
        }
    }

    // Check for circular dependencies (simple DFS)
    if has_circular_dependency(&request.jobs) {
        return Err(AppError::BadRequest(
            "Circular dependency detected in workflow".to_string(),
        ));
    }

    // Reject duplicate job keys. Keys index job_mappings and the key set; duplicates
    // silently collapse, mis-wiring dependencies and leaving orphan jobs.
    if job_keys.len() != request.jobs.len() {
        return Err(AppError::BadRequest(
            "Workflow job keys must be unique".to_string(),
        ));
    }

    // Per-queue defaults for job definitions that omit retry/timeout, and the
    // plan's queue cap for queues this workflow would create.
    let mut queue_defaults: HashMap<String, crate::api::middleware::limits::QueueJobDefaults> =
        HashMap::new();
    for job_def in &request.jobs {
        if !queue_defaults.contains_key(&job_def.queue_name) {
            let defaults = crate::api::middleware::limits::queue_job_defaults(
                state.db.pool(),
                &state.settings.queue,
                &ctx.organization_id,
                &job_def.queue_name,
            )
            .await?;
            queue_defaults.insert(job_def.queue_name.clone(), defaults);
        }
    }
    let new_queues = queue_defaults.values().filter(|d| !d.exists).count() as u64;

    // Reserve this workflow's entire daily-job allowance BEFORE writing anything.
    // One request enqueues every job here, so the old check-then-blind-increment left
    // the widest window of any enqueue path: N concurrent creates all read a count
    // under the cap from check_job_limits above, then each added its full job_count on
    // top, overshooting jobs_per_day by up to N*job_count. Reserving first makes the
    // cap authoritative; the build below is all-or-nothing, so failure refunds.
    let daily_limit = daily_jobs_limit(state.db.pool(), &ctx.organization_id)
        .await
        .unwrap_or(-1);
    let reserved = match try_increment_daily_jobs(
        state.db.pool(),
        &ctx.organization_id,
        job_count as i32,
        daily_limit,
    )
    .await
    {
        Ok(count) if count >= 0 => true,
        Ok(_) => {
            // The whole workflow does not fit under the cap. Nothing is written yet, so
            // reject outright; re-run check_job_limits purely to build the plan-aware
            // body (current/limit/upgrade hints) clients already parse.
            let response = check_job_limits(state.db.pool(), &ctx.organization_id, job_count)
                .await
                .err()
                .unwrap_or_else(|| {
                    (StatusCode::TOO_MANY_REQUESTS, "Daily job limit reached").into_response()
                });
            return Err(AppError::LimitExceeded(Box::new(response)));
        }
        Err(e) => {
            // Counter outage: build the workflow anyway, preserving the warn-only
            // behaviour this path has always had. A broken counter must not turn a
            // valid enqueue into a rejection. Nothing was reserved, so nothing to
            // refund if the build below fails.
            warn!(error = %e, org_id = %ctx.organization_id, "Failed to reserve daily job quota");
            false
        }
    };

    // Build the whole workflow (workflow row + jobs + dependency edges) in ONE
    // transaction. Previously each INSERT ran on the pool independently, so a
    // mid-sequence failure (e.g. a duplicate dependency edge) left a half-built
    // workflow committed — root jobs already runnable, others missing. All-or-nothing.
    //
    // The result is captured rather than `?`-ed straight out so every exit inside —
    // the workflows-cap rejection, a job INSERT, a dependency INSERT — funnels through
    // the single refund site below. The transaction rolls the jobs back, so a charged
    // reservation left behind would burn quota for a workflow that never existed.
    let built: AppResult<(HashMap<String, String>, Vec<WorkflowJobMapping>)> = async {
        let mut tx = state.db.pool().begin().await?;

        // Enforce workflow count / feature availability (Free disables workflows)
        // atomically: the advisory lock serializes concurrent creates for this org so
        // the count + inserts cannot overshoot the plan cap.
        lock_resource(&mut tx, &ctx.organization_id, "workflows").await?;
        if let Err(response) =
            check_resource_limit_conn(&mut tx, &ctx.organization_id, "workflows", 1).await
        {
            return Err(AppError::LimitExceeded(Box::new(response)));
        }
        // Queues this workflow would create count against the plan's queue cap —
        // checked after the workflow feature/cap so a plan without workflows still
        // gets `feature_disabled`, not a queue error. The workflows lock does not
        // cover POST /jobs, which takes the queues lock: without that same lock
        // a first workflow queue and a first job queue both saw zero and both
        // committed. Re-count under the lock; the pre-check can be stale.
        if new_queues > 0 {
            lock_resource(&mut tx, &ctx.organization_id, "queues").await?;
            let mut seen: Vec<&str> = Vec::new();
            let mut still_new = 0u64;
            for job_def in &request.jobs {
                if seen.iter().any(|name| *name == job_def.queue_name) {
                    continue;
                }
                seen.push(job_def.queue_name.as_str());
                if !queue_name_exists(&mut tx, &ctx.organization_id, &job_def.queue_name).await? {
                    still_new += 1;
                }
            }
            if let Err(response) =
                check_new_queue_limit_conn(&mut tx, &ctx.organization_id, still_new).await
            {
                return Err(AppError::LimitExceeded(Box::new(response)));
            }
        }

        sqlx::query(
            r#"
            INSERT INTO workflows (id, organization_id, name, description, status, total_jobs, metadata, created_at)
            VALUES ($1, $2, $3, $4, 'pending', $5, $6, $7)
            "#,
        )
        .bind(&workflow_id)
        .bind(&ctx.organization_id) // Use authenticated org context
        .bind(&request.name)
        .bind(&request.description)
        .bind(request.jobs.len() as i32)
        .bind(&request.metadata)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        // Create jobs and track their IDs
        let mut job_mappings: HashMap<String, String> = HashMap::new();
        let mut response_mappings = Vec::new();

        for (step, job_def) in request.jobs.iter().enumerate() {
            let job_id = uuid::Uuid::new_v4().to_string();
            let has_dependencies = !job_def.depends_on.is_empty();

            // Create the job
            sqlx::query(
                r#"
                INSERT INTO jobs (
                    id, organization_id, queue_name, status, payload, priority,
                    max_retries, timeout_seconds, expires_at, workflow_id, workflow_step,
                    dependency_mode, dependencies_met, created_at, updated_at, workflow_job_key
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $14, $15)
                "#,
            )
            .bind(&job_id)
            .bind(&ctx.organization_id) // Use authenticated org context
            .bind(&job_def.queue_name)
            .bind("pending") // All jobs start as pending, dependencies_met controls processing
            .bind(&job_def.payload)
            .bind(job_def.priority)
            .bind(
                // Client values outside 0..100 are rejected before this. The
                // clamp only bounds a queue or server default.
                job_def
                    .max_retries
                    .or(queue_defaults.get(&job_def.queue_name).map(|d| d.max_retries))
                    .unwrap_or(state.settings.queue.default_max_retries)
                    .clamp(0, 100),
            )
            .bind(
                // Client values outside 1..86400 are rejected before this.
                job_def
                    .timeout_seconds
                    .or(queue_defaults
                        .get(&job_def.queue_name)
                        .map(|d| d.timeout_seconds))
                    .unwrap_or(state.settings.queue.default_timeout_secs)
                    .clamp(1, 86400),
            )
            .bind(job_def.expires_at)
            .bind(&workflow_id)
            .bind(step as i32)
            .bind(job_def.dependency_mode.to_string())
            .bind(!has_dependencies) // dependencies_met = true if no dependencies
            .bind(now)
            // GET /workflows/{id} returns it, so a client can match jobs to steps.
            .bind(&job_def.key)
            .execute(&mut *tx)
            .await?;

            job_mappings.insert(job_def.key.clone(), job_id.clone());
            response_mappings.push(WorkflowJobMapping {
                key: job_def.key.clone(),
                job_id,
            });
        }

        // Create job dependencies
        for job_def in &request.jobs {
            let job_id = &job_mappings[&job_def.key];
            for dep_key in &job_def.depends_on {
                let dep_job_id = &job_mappings[dep_key];
                sqlx::query(
                    r#"
                    INSERT INTO job_dependencies (job_id, depends_on_job_id, dependency_type)
                    VALUES ($1, $2, $3)
                    "#,
                )
                .bind(job_id)
                .bind(dep_job_id)
                .bind(job_def.dependency_mode.to_string())
                .execute(&mut *tx)
                .await?;
            }
        }

        crate::api::handlers::jobs::enforce_active_jobs_on(
            &mut tx,
            &ctx.organization_id,
            request.jobs.len(),
        )
        .await?;
        tx.commit().await?;

        Ok::<(HashMap<String, String>, Vec<WorkflowJobMapping>), AppError>((
            job_mappings,
            response_mappings,
        ))
    }
    .await;

    let (job_mappings, response_mappings) = match built {
        Ok(built) => built,
        Err(e) => {
            // Nothing was committed, so hand the reserved quota back. Refunding via
            // refund_daily_jobs (never a negative increment) keeps a refund that lands
            // after the daily reset from driving the new day's counter negative.
            if reserved {
                if let Err(refund_err) =
                    refund_daily_jobs(state.db.pool(), &ctx.organization_id, job_count as i32).await
                {
                    warn!(error = %refund_err, org_id = %ctx.organization_id,
                        "Failed to refund daily job quota after workflow rollback");
                }
            }
            return Err(e);
        }
    };

    info!(
        workflow_id = %workflow_id,
        name = %request.name,
        jobs_count = request.jobs.len(),
        "Created workflow"
    );

    state
        .metrics
        .jobs_enqueued
        .inc_by(request.jobs.len() as u64);

    // (The daily job counter was already charged by the reservation above — a
    // post-commit increment here could only re-add what is already counted.)

    let announce = state.announcer();
    for job_def in &request.jobs {
        if let Some(job_id) = job_mappings.get(&job_def.key) {
            announce.job_created(
                &ctx.organization_id,
                NewJob {
                    id: job_id,
                    queue_name: &job_def.queue_name,
                    priority: job_def.priority,
                    status: "pending",
                },
                JobSource::Workflow(&workflow_id),
            );
        }
    }

    Ok(Json(CreateWorkflowResponse {
        workflow_id,
        job_ids: response_mappings,
        status: "pending".to_string(),
    }))
}

/// The transaction of [`retry`]: the steps it reset.
async fn retry_in_transaction(
    state: &AppState,
    ctx: &ApiKeyContext,
    workflow_id: &str,
) -> AppResult<Vec<ChangedJob>> {
    // Reset the jobs AND flip the workflow back to running in ONE transaction:
    // previously these were separate statements, so when the (buggy) workflow
    // UPDATE failed the jobs were already reset to pending while the workflow
    // stayed 'failed' — a divergent state the reset jobs could never recover from.
    let mut tx = state.db.pool().begin().await?;
    require_workflow_access(&mut *tx, ctx, workflow_id).await?;

    // The max_workflows cap counts pending/running workflows only, so flipping a
    // failed workflow back to running takes a slot just like create does and pays
    // for it under the same advisory lock. Taken before the row lock below so the
    // lock order matches create (advisory lock, then rows).
    lock_resource(&mut tx, &ctx.organization_id, "workflows").await?;

    // Verify + lock the workflow row inside the transaction. `FOR UPDATE` serializes
    // concurrent retries of the same workflow: the second caller blocks here until the
    // first commits, then observes status='running' and is rejected — instead of both
    // reading 'failed' outside the tx (TOCTOU) and double-resetting the jobs. An early
    // Err return below drops the tx, rolling back with no changes applied.
    let workflow: Workflow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(workflows),
        " FROM workflows WHERE id = $1 AND organization_id = $2 FOR UPDATE"
    ))
    .bind(workflow_id)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Workflow {} not found", workflow_id)))?;

    // Only allow retry on failed workflows
    if workflow.status_enum() != crate::models::WorkflowStatus::Failed {
        return Err(AppError::BadRequest(format!(
            "Cannot retry workflow with status '{}'. Only failed workflows can be retried.",
            workflow.status
        )));
    }

    // A failed workflow is outside the cap's count; running it again adds one. A plan
    // without workflows (Free after a downgrade) gets feature_disabled here.
    if let Err(response) =
        check_resource_limit_conn(&mut tx, &ctx.organization_id, "workflows", 1).await
    {
        return Err(AppError::LimitExceeded(Box::new(response)));
    }

    // Reset failed and dead-lettered jobs, and dependents the failure cascade
    // cancelled (`last_error` is one of the sweep reasons). A step someone
    // cancelled keeps `last_error` NULL and stays cancelled: job retry and DLQ
    // retry already reopen only those sweep reasons. `dependencies_met` is
    // recomputed from the current dependency states via
    // check_job_dependencies_met(id): a reset dependent whose parent is also
    // being reset re-gates (FALSE) and is released by the completion trigger
    // when the parent re-completes; one whose parent already completed is
    // runnable immediately (TRUE).
    // RETURNING carries each job's status before the reset (from the FROM
    // list, read in the same statement) for its job.retried event.
    let retried: Vec<ChangedJob> = sqlx::query_as(
        r#"
        UPDATE jobs
        SET status = 'pending',
            retry_count = 0,
            last_error = NULL,
            completed_at = NULL,
            -- As in the retry of a single job. started_at stays too: it tells the
            -- expiry sweep that this job has run before.
            expires_at = CASE WHEN jobs.expires_at <= NOW() THEN NULL ELSE jobs.expires_at END,
            dependencies_met = check_job_dependencies_met(jobs.id),
            updated_at = NOW()
        FROM (
            SELECT id, status FROM jobs
            WHERE workflow_id = $1
              AND organization_id = $2
              AND (
                  status IN ('failed', 'deadletter')
                  OR (status = 'cancelled' AND last_error = ANY($3))
              )
        ) AS prev
        WHERE jobs.id = prev.id
          AND jobs.workflow_id = $1
          AND jobs.organization_id = $2
          AND (
              jobs.status IN ('failed', 'deadletter')
              OR (jobs.status = 'cancelled' AND jobs.last_error = ANY($3))
          )
        RETURNING jobs.id, jobs.queue_name, jobs.workflow_id, prev.status AS old_status
        "#,
    )
    .bind(workflow_id)
    .bind(&ctx.organization_id)
    .bind(DEPENDENCY_CANCEL_REASONS)
    .fetch_all(&mut *tx)
    .await?;

    // Nothing to run again: the failed steps were deleted (DLQ purge, queue
    // delete, DELETE /jobs/{id}), and the delete trigger gave their
    // dependents a reason no retry re-opens. Flipping the workflow to
    // running would only leave it for the sweep to close as cancelled.
    // Dropping the transaction rolls back the lock and leaves it failed.
    if retried.is_empty() {
        return Err(AppError::Conflict(
            "Workflow has no failed steps left to retry".to_string(),
        ));
    }

    let retried_ids: Vec<String> = retried.iter().map(|job| job.id.clone()).collect();
    // The jobs are live again: their copies go, as with every other retry.
    sqlx::query("DELETE FROM dead_letter_queue WHERE job_id = ANY($1) AND organization_id = $2")
        .bind(&retried_ids)
        .bind(&ctx.organization_id)
        .execute(&mut *tx)
        .await?;
    crate::queue::record_job_events(
        &mut tx,
        &retried_ids,
        "retried",
        serde_json::json!({ "source": events::RETRY_SOURCE_WORKFLOW }),
    )
    .await?;

    // Back to running, with the steps as they are now. NOTE: the workflows table
    // has no `updated_at` column.
    sqlx::query(
        r#"
        UPDATE workflows
        SET status = 'running',
            completed_at = NULL,
            completed_jobs = (SELECT completed FROM workflow_step_counts(workflows.id)),
            failed_jobs = (SELECT failed FROM workflow_step_counts(workflows.id))
        WHERE id = $1 AND organization_id = $2
        "#,
    )
    .bind(workflow_id)
    .bind(&ctx.organization_id)
    .execute(&mut *tx)
    .await?;

    // All steps come back or none: at the active-jobs cap the workflow stays
    // failed and can be retried later.
    crate::api::handlers::jobs::enforce_active_jobs_on(
        &mut tx,
        &ctx.organization_id,
        retried.len(),
    )
    .await?;
    tx.commit().await?;
    Ok(retried)
}

/// Retry failed jobs in a workflow
///
/// Resets all failed/deadletter jobs back to pending and resumes the workflow.
pub async fn retry(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(workflow_id): Path<String>,
) -> AppResult<Json<WorkflowResponse>> {
    settle::to_the_end(retry_and_announce(state, ctx, workflow_id)).await
}

/// [`retry`] with its announcement.
async fn retry_and_announce(
    state: AppState,
    ctx: ApiKeyContext,
    workflow_id: String,
) -> AppResult<Json<WorkflowResponse>> {
    let retried = repeat_on_conflict("workflow retry", || {
        retry_in_transaction(&state, &ctx, &workflow_id)
    })
    .await?;
    let jobs_retried = retried.len() as u64;

    info!(
        workflow_id = %workflow_id,
        org_id = %ctx.organization_id,
        jobs_retried = jobs_retried,
        "Retried workflow"
    );

    state.metrics.jobs_retried.inc_by(jobs_retried);
    state.metrics.jobs_pending.add(jobs_retried as i64);
    let announce = state.announcer();
    for job in &retried {
        announce.job_retried(
            &ctx.organization_id,
            job,
            "pending",
            events::RETRY_SOURCE_WORKFLOW,
        );
    }

    // Fetch and return the updated workflow
    let workflow: Workflow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(workflows),
        " FROM workflows WHERE id = $1 AND organization_id = $2"
    ))
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Workflow {} not found", workflow_id)))?;

    Ok(Json(workflow.into()))
}

/// Cancel a workflow
///
pub async fn cancel(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(workflow_id): Path<String>,
) -> AppResult<Json<WorkflowResponse>> {
    settle::to_the_end(cancel_and_announce(state, ctx, workflow_id)).await
}

/// [`cancel`] with its announcement.
async fn cancel_and_announce(
    state: AppState,
    ctx: ApiKeyContext,
    workflow_id: String,
) -> AppResult<Json<WorkflowResponse>> {
    // Everyone locks the steps before the workflow, but a step that comes back
    // to `pending` meanwhile (a lost lease) is locked after it. Postgres aborts
    // one side of such a cycle. The whole cancel is one transaction, so it can
    // run again.
    let mut attempt = 0;
    let (workflow, cancelled) = loop {
        attempt += 1;
        match cancel_workflow_once(&state, &ctx, &workflow_id).await {
            Err(AppError::Database(e)) if attempt < 3 && crate::db::is_conflict(&e) => {
                warn!(workflow_id = %workflow_id, attempt, "Workflow cancel hit a deadlock; retrying");
            }
            other => break other?,
        }
    };

    info!(workflow_id = %workflow_id, org_id = %ctx.organization_id, "Cancelled workflow");

    let announce = state.announcer();
    for job in &cancelled {
        announce.job_cancelled(&ctx.organization_id, job, Some(REASON_WORKFLOW_CANCELLED));
    }

    Ok(Json(workflow.into()))
}

/// One attempt of [`cancel`]: lock, check, cancel and read back in a single
/// transaction. Returns the steps it cancelled as well.
async fn cancel_workflow_once(
    state: &AppState,
    ctx: &ApiKeyContext,
    workflow_id: &str,
) -> AppResult<(Workflow, Vec<ChangedJob>)> {
    let workflow_id = workflow_id.to_string();
    let mut tx = state.db.pool().begin().await?;
    require_workflow_access(&mut *tx, ctx, &workflow_id).await?;

    // The steps first, in id order, and then the workflow: the order in which a
    // step that completes takes its dependents and the workflow. The other way
    // round a cancel and a completion waited for each other, and Postgres
    // stopped the completion: the worker got a 500 for finished work.
    let waiting: HashMap<String, String> = sqlx::query_as(
        r#"
        SELECT id, status FROM jobs
        WHERE workflow_id = $1 AND organization_id = $2 AND status IN ('pending', 'scheduled')
        ORDER BY id
        FOR NO KEY UPDATE
        "#,
    )
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();

    // Lock the workflow row so cancellation serializes with retry and other workflow
    // state transitions. All workflow/job changes below commit or roll back together.
    let current_status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM workflows WHERE id = $1 AND organization_id = $2 FOR UPDATE",
    )
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current_status) = current_status else {
        return Err(AppError::NotFound(format!(
            "Workflow {} not found",
            workflow_id
        )));
    };
    // A finished workflow stays finished: cancelling one used to overwrite its
    // `completed`/`failed` outcome and completed_at. Same 409 as cancelling a
    // job that is no longer pending.
    if !matches!(
        WorkflowStatus::from(current_status.clone()),
        WorkflowStatus::Pending | WorkflowStatus::Running
    ) {
        return Err(AppError::Conflict(format!(
            "Workflow is already {}; only pending or running workflows can be cancelled",
            current_status
        )));
    }

    sqlx::query(
        "UPDATE workflows SET status = 'cancelled', completed_at = NOW() WHERE id = $1 AND organization_id = $2",
    )
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .execute(&mut *tx)
    .await?;

    // Cancel only pending/scheduled jobs belonging to this organization's workflow.
    let cancelled: Vec<(String, String)> = sqlx::query_as(
        r#"
        UPDATE jobs
        SET status = 'cancelled', completed_at = NOW(), updated_at = NOW()
        WHERE workflow_id = $1 AND organization_id = $2 AND status IN ('pending', 'scheduled')
        RETURNING id, queue_name
        "#,
    )
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .fetch_all(&mut *tx)
    .await?;
    let cancelled_ids: Vec<String> = cancelled.iter().map(|(id, _)| id.clone()).collect();
    crate::queue::record_job_events(
        &mut tx,
        &cancelled_ids,
        "cancelled",
        serde_json::json!({ "source": "workflow_cancel" }),
    )
    .await?;

    // Fetch the response inside the transaction so it reflects the committed state.
    let workflow: Workflow = sqlx::query_as(concat!(
        "SELECT ",
        columns!(workflows),
        " FROM workflows WHERE id = $1 AND organization_id = $2"
    ))
    .bind(&workflow_id)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Workflow {} not found", workflow_id)))?;

    tx.commit().await?;
    let cancelled = cancelled
        .into_iter()
        .map(|(id, queue_name)| ChangedJob {
            // A step that came back to `pending` after the lock was taken is not
            // in the list.
            old_status: waiting
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "pending".to_string()),
            id,
            queue_name,
            workflow_id: Some(workflow_id.clone()),
        })
        .collect();
    Ok((workflow, cancelled))
}

/// Get job dependencies
///
pub async fn get_job_dependencies(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(job_id): Path<String>,
) -> AppResult<Json<JobWithDependencies>> {
    // First verify the target job belongs to this organization and queue scope.
    let job_exists: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM jobs WHERE id = $1 AND organization_id = $2 AND queue_in_key_scope(queue_name, $3::TEXT[])",
    )
            .bind(&job_id)
            .bind(&ctx.organization_id)
            .bind(ctx.queue_scope_filter())
            .fetch_optional(state.db.pool())
            .await?;

    if job_exists.is_none() {
        return Err(AppError::NotFound(format!("Job {} not found", job_id)));
    }

    // Get job's dependencies - filter by org to prevent cross-tenant leakage
    let dependencies: Vec<DependencyInfo> = sqlx::query_as(
        r#"
        SELECT j.id as job_id, j.queue_name, j.status
        FROM job_dependencies jd
        JOIN jobs j ON j.id = jd.depends_on_job_id
        WHERE jd.job_id = $1 AND j.organization_id = $2
        "#,
    )
    .bind(&job_id)
    .bind(&ctx.organization_id)
    .fetch_all(state.db.pool())
    .await?;
    if dependencies
        .iter()
        .any(|job| !ctx.can_access_queue(&job.queue_name))
    {
        return Err(AppError::NotFound("Job not found".to_string()));
    }

    // Get job's dependents - filter by org
    let dependents: Vec<DependencyInfo> = sqlx::query_as(
        r#"
        SELECT j.id as job_id, j.queue_name, j.status
        FROM job_dependencies jd
        JOIN jobs j ON j.id = jd.job_id
        WHERE jd.depends_on_job_id = $1 AND j.organization_id = $2
        "#,
    )
    .bind(&job_id)
    .bind(&ctx.organization_id)
    .fetch_all(state.db.pool())
    .await?;
    if dependents
        .iter()
        .any(|job| !ctx.can_access_queue(&job.queue_name))
    {
        return Err(AppError::NotFound("Job not found".to_string()));
    }

    // Get dependencies_met status - already verified org ownership above
    let (dependencies_met,): (bool,) = sqlx::query_as(
        "SELECT COALESCE(dependencies_met, TRUE) FROM jobs WHERE id = $1 AND organization_id = $2",
    )
    .bind(&job_id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    .unwrap_or((true,));

    Ok(Json(JobWithDependencies {
        job_id,
        dependencies,
        dependents,
        dependencies_met,
    }))
}

/// Add dependencies to an existing job
///
pub async fn add_dependencies(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(job_id): Path<String>,
    ValidatedJson(request): ValidatedJson<AddDependenciesRequest>,
) -> AppResult<Json<AddDependenciesResponse>> {
    let added = repeat_on_conflict("add dependencies", || {
        add_dependencies_in_transaction(&state, &ctx, &job_id, &request)
    });
    Ok(Json(added.await?))
}

/// The transaction of [`add_dependencies`].
async fn add_dependencies_in_transaction(
    state: &AppState,
    ctx: &ApiKeyContext,
    job_id: &str,
    request: &AddDependenciesRequest,
) -> AppResult<AddDependenciesResponse> {
    // Serialize dependency-graph mutations per org in a transaction guarded by an
    // advisory lock. would_create_cycle + the edge INSERT were separate statements, so
    // two concurrent calls (A->B and B->A) could each pass the cycle check before either
    // edge existed and both insert, forming a cycle that deadlocks the jobs forever. The
    // lock forces the second caller to wait until the first commits, so its cycle check
    // observes the first edge.
    let mut tx = state.db.pool().begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("job_deps:{}", ctx.organization_id))
        .execute(&mut *tx)
        .await?;

    // Authorize every involved job after acquiring the graph lock, so the checks and
    // mutation observe one serialized database state.
    let target_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE id = $1 AND organization_id = $2 AND queue_in_key_scope(queue_name, $3::TEXT[]))",
    )
    .bind(job_id)
    .bind(&ctx.organization_id)
    .bind(ctx.queue_scope_filter())
    .fetch_one(&mut *tx)
    .await?;
    if !target_exists {
        return Err(AppError::NotFound(format!("Job {} not found", job_id)));
    }

    for dep_job_id in &request.depends_on {
        let dep_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE id = $1 AND organization_id = $2 AND queue_in_key_scope(queue_name, $3::TEXT[]))",
        )
        .bind(dep_job_id)
        .bind(&ctx.organization_id)
        .bind(ctx.queue_scope_filter())
        .fetch_one(&mut *tx)
        .await?;
        if !dep_exists {
            return Err(AppError::NotFound(format!(
                "Dependency job {} not found in your organization",
                dep_job_id
            )));
        }
    }

    // Refuse self and cyclic edges before changing anything. They used to be
    // skipped with a 200 (`dependencies_added: 0`) after the job's
    // dependency_mode had already been rewritten. Checking every edge up front is
    // enough: all new edges leave `job_id`, so none of them can be part of a path
    // back into it.
    for dep_job_id in &request.depends_on {
        if dep_job_id == job_id {
            return Err(AppError::BadRequest(
                "A job cannot depend on itself".to_string(),
            ));
        }
        if would_create_cycle(&mut *tx, job_id, dep_job_id).await? {
            return Err(AppError::BadRequest(format!(
                "Depending on job {} would create a circular dependency",
                dep_job_id
            )));
        }
    }

    // Hold the dependencies still until commit. A dependency completing
    // concurrently otherwise left the job gated for ever: its completion
    // trigger could not see the uncommitted edge, and the recompute below
    // could not see the uncommitted completion. FOR SHARE waits for a running
    // status change to commit (the recompute is a later statement, so it sees
    // it) and makes a later one wait for this commit (its trigger then sees
    // the edge). Locked in id order so two calls cannot deadlock each other.
    let held: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM jobs WHERE id = ANY($1) AND organization_id = $2 ORDER BY id FOR SHARE",
    )
    .bind(&request.depends_on)
    .bind(&ctx.organization_id)
    .fetch_all(&mut *tx)
    .await?;
    // Deleted since the check above.
    if let Some(gone) = request.depends_on.iter().find(|id| !held.contains(id)) {
        return Err(AppError::NotFound(format!(
            "Dependency job {gone} not found in your organization"
        )));
    }

    // Then the job itself, in the order in which a completion locks them. One that
    // a worker has already, or that has ended, does not wait any more: the answer
    // was a 200 with `dependencies_met: false` while it ran.
    let job: Option<(String, String)> = sqlx::query_as(
        "SELECT status, COALESCE(dependency_mode, 'all') FROM jobs \
         WHERE id = $1 AND organization_id = $2 FOR NO KEY UPDATE",
    )
    .bind(job_id)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((status, stored_mode)) = job else {
        return Err(AppError::NotFound(format!("Job {} not found", job_id)));
    };
    if !matches!(status.as_str(), "pending" | "scheduled") {
        return Err(AppError::Conflict(format!(
            "Job is already {status}; only a pending or scheduled job can wait for others"
        )));
    }
    // Omitting the mode keeps the job's own, rather than defaulting to `all`.
    let mode = match &request.dependency_mode {
        Some(mode) => mode.to_string(),
        None => stored_mode,
    };

    // Add dependencies
    let mut added = 0;
    for dep_job_id in &request.depends_on {
        let result = sqlx::query(
            r#"
            INSERT INTO job_dependencies (job_id, depends_on_job_id, dependency_type)
            VALUES ($1, $2, $3)
            ON CONFLICT (job_id, depends_on_job_id) DO NOTHING
            "#,
        )
        .bind(job_id)
        .bind(dep_job_id)
        .bind(&mode)
        .execute(&mut *tx)
        .await?;

        added += result.rows_affected() as i32;
    }

    let dependencies_met: bool = if added > 0 {
        // SECURITY: Include organization_id for defense-in-depth
        sqlx::query("UPDATE jobs SET dependency_mode = $1 WHERE id = $2 AND organization_id = $3")
            .bind(&mode)
            .bind(job_id)
            .bind(&ctx.organization_id)
            .execute(&mut *tx)
            .await?;

        // Check if dependencies are met. Fail closed: a decode/SQL error must not
        // mark the job runnable (unwrap_or(true) would enqueue it with unmet deps).
        let met: bool = sqlx::query_scalar("SELECT check_job_dependencies_met($1)")
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await?;

        sqlx::query("UPDATE jobs SET dependencies_met = $1 WHERE id = $2 AND organization_id = $3")
            .bind(met)
            .bind(job_id)
            .bind(&ctx.organization_id)
            .execute(&mut *tx)
            .await?;
        met
    } else {
        // Every edge already existed: the job is unchanged, so report its flag
        // as it stands.
        sqlx::query_scalar(
            "SELECT COALESCE(dependencies_met, TRUE) FROM jobs WHERE id = $1 AND organization_id = $2",
        )
        .bind(job_id)
        .bind(&ctx.organization_id)
        .fetch_one(&mut *tx)
        .await?
    };

    tx.commit().await?;

    Ok(AddDependenciesResponse {
        dependencies_added: added,
        dependencies_met,
    })
}

/// Valid workflow statuses for filtering
const VALID_WORKFLOW_STATUSES: &[&str] =
    &["pending", "running", "completed", "failed", "cancelled"];

/// Maximum workflows per page
const MAX_WORKFLOWS_PER_PAGE: i64 = 100;

/// Query parameters for listing workflows
///
#[derive(Debug, Deserialize)]
pub struct ListWorkflowsQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

impl ListWorkflowsQuery {
    /// The status to filter by; blank is none. An unknown one was ignored, and the
    /// answer was the whole list.
    pub fn status_filter(&self) -> AppResult<Option<&str>> {
        let status = self.status.as_deref().map(str::trim).unwrap_or_default();
        if status.is_empty() {
            return Ok(None);
        }
        if !VALID_WORKFLOW_STATUSES.contains(&status) {
            return Err(AppError::Validation(format!(
                "Unknown workflow status '{status}'; use one of {}",
                VALID_WORKFLOW_STATUSES.join(", ")
            )));
        }
        Ok(Some(status))
    }

    /// Return bounded limit
    pub fn safe_limit(&self) -> i64 {
        self.limit.unwrap_or(50).clamp(1, MAX_WORKFLOWS_PER_PAGE)
    }
}

/// Check if adding a dependency would create a cycle
async fn would_create_cycle<'e, E>(
    executor: E,
    job_id: &str,
    depends_on_job_id: &str,
) -> Result<bool, AppError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    // Check if depends_on_job_id transitively depends on job_id
    let has_cycle: bool = sqlx::query_scalar(
        r#"
        WITH RECURSIVE dep_chain AS (
            SELECT depends_on_job_id
            FROM job_dependencies
            WHERE job_id = $1

            UNION

            SELECT jd.depends_on_job_id
            FROM job_dependencies jd
            JOIN dep_chain dc ON dc.depends_on_job_id = jd.job_id
        )
        SELECT EXISTS(SELECT 1 FROM dep_chain WHERE depends_on_job_id = $2)
        "#,
    )
    .bind(depends_on_job_id)
    .bind(job_id)
    .fetch_one(executor)
    .await?;

    Ok(has_cycle)
}

/// Check for circular dependencies in workflow definition
fn has_circular_dependency(jobs: &[crate::models::WorkflowJobDefinition]) -> bool {
    use std::collections::HashSet;

    // Build adjacency list
    let job_deps: HashMap<String, Vec<String>> = jobs
        .iter()
        .map(|j| (j.key.clone(), j.depends_on.clone()))
        .collect();

    fn visit(
        key: &str,
        job_deps: &HashMap<String, Vec<String>>,
        visiting: &mut HashSet<String>,
        visited: &mut HashSet<String>,
    ) -> bool {
        if visited.contains(key) {
            return false;
        }
        if visiting.contains(key) {
            return true; // Cycle detected
        }

        visiting.insert(key.to_string());

        if let Some(deps) = job_deps.get(key) {
            for dep in deps {
                if visit(dep, job_deps, visiting, visited) {
                    return true;
                }
            }
        }

        visiting.remove(key);
        visited.insert(key.to_string());
        false
    }

    let mut visiting = HashSet::new();
    let mut visited = HashSet::new();

    for key in job_deps.keys() {
        if visit(key, &job_deps, &mut visiting, &mut visited) {
            return true;
        }
    }

    false
}

// Manual implementation for DependencyInfo
impl<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> for DependencyInfo {
    fn from_row(row: &'r sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        Ok(DependencyInfo {
            job_id: row.try_get("job_id")?,
            queue_name: row.try_get("queue_name")?,
            status: row.try_get("status")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{DependencyMode, WorkflowJobDefinition};

    #[test]
    fn test_circular_dependency_detection_none() {
        let jobs = vec![
            WorkflowJobDefinition {
                key: "job1".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec![],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
            WorkflowJobDefinition {
                key: "job2".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["job1".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
        ];

        assert!(!has_circular_dependency(&jobs));
    }

    #[test]
    fn test_circular_dependency_detection_simple() {
        let jobs = vec![
            WorkflowJobDefinition {
                key: "job1".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["job2".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
            WorkflowJobDefinition {
                key: "job2".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["job1".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
        ];

        assert!(has_circular_dependency(&jobs));
    }

    #[test]
    fn test_circular_dependency_detection_transitive() {
        let jobs = vec![
            WorkflowJobDefinition {
                key: "job1".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["job3".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
            WorkflowJobDefinition {
                key: "job2".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["job1".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
            WorkflowJobDefinition {
                key: "job3".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["job2".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
        ];

        assert!(has_circular_dependency(&jobs));
    }

    #[test]
    fn test_circular_dependency_detection_diamond() {
        // Diamond dependency (not circular):
        // A
        // / \
        // B   C
        // \ /
        // D
        let jobs = vec![
            WorkflowJobDefinition {
                key: "A".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec![],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
            WorkflowJobDefinition {
                key: "B".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["A".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
            WorkflowJobDefinition {
                key: "C".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["A".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
            WorkflowJobDefinition {
                key: "D".to_string(),
                queue_name: "q".to_string(),
                payload: serde_json::json!({}),
                depends_on: vec!["B".to_string(), "C".to_string()],
                dependency_mode: DependencyMode::All,
                priority: 0,
                max_retries: None,
                timeout_seconds: None,
                expires_at: None,
            },
        ];

        assert!(!has_circular_dependency(&jobs));
    }
}
