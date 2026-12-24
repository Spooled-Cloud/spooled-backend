//! Webhook handlers

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use chrono::Utc;
use sqlx::{Postgres, QueryBuilder};
use uuid::Uuid;

use crate::api::handlers::jobs::{paged, split_page};
use crate::api::handlers::require_unrestricted_key;
use crate::api::middleware::limits::{
    check_job_limits, check_payload_size, daily_jobs_limit, refund_daily_jobs,
    try_increment_daily_jobs,
};
use crate::api::middleware::ValidatedJson;
use crate::api::AppState;
use crate::config::Environment;
use crate::error::{AppError, AppResult};
use crate::models::{
    normalize_idempotency_key, ApiKeyContext, CustomWebhookRequest, CustomWebhookResponse,
    ListInboundDeliveriesQuery, WebhookDeliverySummary, INBOUND_DELIVERY_CREATED,
    INBOUND_DELIVERY_DUPLICATE,
};

/// Maximum webhook payload size (5MB)
const MAX_WEBHOOK_PAYLOAD_SIZE: usize = 5 * 1024 * 1024;

/// Validate that webhooks are received over HTTPS in production
///
/// Checks the X-Forwarded-Proto header (set by reverse proxies like nginx, ALB, etc.)
/// to ensure the original request was made over HTTPS.
fn validate_https_in_production(state: &AppState, headers: &HeaderMap) -> AppResult<()> {
    // Only enforce in production
    if state.settings.server.environment != Environment::Production {
        return Ok(());
    }

    // Check X-Forwarded-Proto header (set by reverse proxy)
    let proto = headers
        .get("X-Forwarded-Proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");

    if proto != "https" {
        tracing::warn!(
            proto = proto,
            "Webhook rejected: HTTPS required in production"
        );
        return Err(AppError::BadRequest(
            "HTTPS is required for webhooks in production".to_string(),
        ));
    }

    Ok(())
}

/// Validate queue name for safety
fn validate_queue_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Sanitize a string for use in queue name
fn sanitize_queue_name(name: &str) -> String {
    name.chars()
        .take(64) // Limit length
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

// GitHub and Stripe webhook handlers removed as requested
// - GitHub: Not needed for this platform
// - Stripe (for job ingestion): Removed because it used a global secret which doesn't
//   work for multi-tenant. The /billing/webhook endpoint handles platform billing.
// See git history for implementation details

/// Write the inbound webhook log entry of a delivery: the `(id, queue)` of the
/// job it resolved to, and whether it created that job
/// (`GET /webhooks/deliveries` shows both).
async fn record_delivery<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    org_id: &str,
    event_type: &str,
    payload_json: &str,
    (job_id, queue_name): (&str, &str),
    status: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        INSERT INTO webhook_deliveries (id, organization_id, provider, event_type, payload, matched_queue, created_at, job_id, status)
        VALUES ($1, $2, 'custom', $3, $4::JSONB, $5, NOW(), $6, $7)
        "#,
    )
    .bind(Uuid::new_v4().to_string())
    .bind(org_id)
    .bind(event_type)
    .bind(payload_json)
    .bind(queue_name)
    .bind(job_id)
    .bind(status)
    .execute(executor)
    .await?;
    Ok(())
}

/// Handle custom webhook
///
/// Now requires organization_id in path
/// Now validates webhook authorization token
/// In production mode, requires HTTPS.
pub async fn custom(
    State(state): State<AppState>,
    Path(org_id): Path<String>,
    headers: HeaderMap,
    ValidatedJson(request): ValidatedJson<CustomWebhookRequest>,
) -> AppResult<Json<CustomWebhookResponse>> {
    // In production, require HTTPS for webhooks
    validate_https_in_production(&state, &headers)?;
    // Validate webhook authorization token
    let webhook_token = headers.get("X-Webhook-Token").and_then(|v| v.to_str().ok());

    // A soft-deleted org answers like an unknown one: every other entry point
    // already refuses plan_tier 'deleted', and this one kept creating jobs for any
    // upstream still holding the org's token.
    let org_data: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, settings->>'webhook_token' as webhook_token FROM organizations \
         WHERE id = $1 AND plan_tier <> 'deleted'",
    )
    .bind(&org_id)
    .fetch_optional(state.db.pool())
    .await?;

    let Some((_org_id, configured_token)) = org_data else {
        return Err(AppError::NotFound(format!(
            "Organization {} not found",
            org_id
        )));
    };

    // SECURITY: Always require a token.
    // Historically, the token was optional which made the ingestion endpoint effectively public
    // for orgs without a token configured. That is unsafe for multi-tenant environments.
    require_webhook_token(configured_token.as_deref(), webhook_token)?;

    let job_id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let priority = request.priority.unwrap_or(0);
    // `""` and whitespace are not keys. The unique index treats them as values,
    // so every blank delivery of the org collapsed onto the first job. POST
    // /jobs already normalizes these to "no key".
    let idempotency_key = normalize_idempotency_key(request.idempotency_key.clone());

    // Enforce plan limits for webhook-ingested jobs too (same as /jobs).
    let payload_json = serde_json::to_string(&request.payload).unwrap_or_default();

    // Hard safety cap for webhook payloads (separate from plan payload limit).
    if payload_json.len() > MAX_WEBHOOK_PAYLOAD_SIZE {
        return Err(AppError::BadRequest(format!(
            "Webhook payload too large ({} bytes, max {} bytes)",
            payload_json.len(),
            MAX_WEBHOOK_PAYLOAD_SIZE
        )));
    }

    let event_type = request
        .event_type
        .clone()
        .unwrap_or_else(|| "custom".to_string());

    // A repeated delivery creates nothing, so it is answered before any limit,
    // as POST /jobs does. At a full cap it got a 429 although its job existed,
    // and the provider kept repeating it or gave the endpoint up.
    if let Some(ref key) = idempotency_key {
        if let Some(existing) =
            crate::queue::find_idempotent_replay(state.db.pool(), &org_id, key, None).await?
        {
            record_delivery(
                state.db.pool(),
                &org_id,
                &event_type,
                &payload_json,
                (&existing.id, &existing.queue_name),
                INBOUND_DELIVERY_DUPLICATE,
            )
            .await?;
            return Ok(Json(CustomWebhookResponse {
                job_id: existing.id,
                queue_name: existing.queue_name,
                status: existing.status,
            }));
        }
    }

    if let Err(response) = check_payload_size(state.db.pool(), &org_id, payload_json.len()).await {
        return Err(AppError::LimitExceeded(Box::new(response)));
    }

    if let Err(response) = check_job_limits(state.db.pool(), &org_id, 1).await {
        return Err(AppError::LimitExceeded(Box::new(response)));
    }

    // Reserve the daily quota slot *before* inserting. check_job_limits above only
    // reads a snapshot of today's count, so N concurrent deliveries all observe a
    // count under the cap, all insert, and all increment afterwards — the cap is
    // overshot in proportion to concurrency. This endpoint is reachable by any
    // upstream holding the webhook token and providers replay events in parallel
    // bursts, so that window is the normal case here, not a rarity.
    let daily_limit = daily_jobs_limit(state.db.pool(), &org_id)
        .await
        .unwrap_or(-1);
    let quota_reserved =
        match try_increment_daily_jobs(state.db.pool(), &org_id, 1, daily_limit).await {
            Ok(count) if count >= 0 => true,
            Ok(_) => {
                // Over the cap and nothing inserted yet, so there is nothing to unwind.
                // Reuse check_job_limits for the response so the body matches the
                // pre-insert rejection above instead of inventing a second shape.
                let response = check_job_limits(state.db.pool(), &org_id, 1)
                    .await
                    .err()
                    .unwrap_or_else(|| {
                        (StatusCode::TOO_MANY_REQUESTS, "Daily job limit reached").into_response()
                    });
                return Err(AppError::LimitExceeded(Box::new(response)));
            }
            Err(e) => {
                // A counter outage must not bounce an accepted delivery — the sender
                // would just retry it forever. Proceed uncounted, as before, and
                // remember there is no reservation to refund below.
                tracing::warn!(error = %e, org_id = %org_id, "Failed to reserve daily job quota");
                false
            }
        };

    // Insert job with idempotency support and return ID to detect new vs duplicate.
    // Retry/timeout come from the target queue's config when it has one. A lookup
    // failure falls back to server defaults rather than rejecting the delivery.
    // A queue name the organization does not have yet opens a queue, so it is
    // charged against the plan's queue cap exactly as `POST /jobs` does (API-1:
    // deliveries used to open any number of queues, a Free org reached 5 of 2).
    let queue_defaults = crate::api::middleware::limits::queue_job_defaults(
        state.db.pool(),
        &state.settings.queue,
        &org_id,
        &request.queue_name,
    )
    .await
    .unwrap_or(crate::api::middleware::limits::QueueJobDefaults {
        max_retries: state.settings.queue.default_max_retries,
        timeout_seconds: state.settings.queue.default_timeout_secs,
        exists: true,
    });
    let max_retries = queue_defaults.max_retries.clamp(0, 100);
    let timeout_seconds = queue_defaults.timeout_seconds.clamp(1, 86400);
    // RETURNING carries queue_name and status as well: on an idempotent replay the
    // conflicting row is an existing job that may already be processing/completed and
    // may live in a different queue, so answering a hardcoded "pending" and echoing the
    // request's queue would report a state the caller does not have.
    let insert_result: Result<(String, String, String), AppError> = async {
        let mut tx = state.db.pool().begin().await?;
        // The queues lock and the cap check stay held until the insert commits,
        // so concurrent deliveries to new names cannot pass the cap together.
        crate::api::handlers::jobs::enforce_new_queue_on(
            &mut tx,
            &org_id,
            &request.queue_name,
            !queue_defaults.exists,
        )
        .await
        .map_err(|guard| match guard {
            crate::api::handlers::jobs::EnqueueGuardError::Database(e) => AppError::Database(e),
            crate::api::handlers::jobs::EnqueueGuardError::Limit(response) => {
                AppError::LimitExceeded(Box::new(response))
            }
        })?;
        let row = sqlx::query_as::<_, (String, String, String)>(
            r#"
            INSERT INTO jobs (
                id, organization_id, queue_name, status, payload, priority,
                max_retries, timeout_seconds, created_at, updated_at, idempotency_key
            )
            VALUES ($1, $2, $3, 'pending', $4::JSONB, $5, $6, $7, $8, $8, $9)
            ON CONFLICT (organization_id, idempotency_key) WHERE idempotency_key IS NOT NULL
            DO NOTHING
            RETURNING id, queue_name, status
            "#,
        )
        .bind(&job_id)
        .bind(&org_id) // Use org_id from path
        .bind(&request.queue_name)
        .bind(&payload_json)
        .bind(priority)
        .bind(max_retries)
        .bind(timeout_seconds)
        .bind(now)
        .bind(&idempotency_key)
        .fetch_optional(&mut *tx)
        .await?;
        // A replay inserts nothing and leaves the existing job untouched
        // (CORE-7); the delivery resolves to it, in whatever queue it is.
        let row = match row {
            Some(row) => row,
            None => {
                let replay = crate::queue::find_idempotent_replay(
                    &mut *tx,
                    &org_id,
                    idempotency_key.as_deref().unwrap_or_default(),
                    None,
                )
                .await?
                .ok_or_else(|| {
                    AppError::Conflict(crate::models::IDEMPOTENCY_KEY_IN_USE.to_string())
                })?;
                (replay.id, replay.queue_name, replay.status)
            }
        };
        // The log entry is part of the delivery. Written after the commit, a
        // failure answered 500 for a job that existed: the sender repeated the
        // event, and without a key it ran twice.
        record_delivery(
            &mut *tx,
            &org_id,
            &event_type,
            &payload_json,
            (&row.0, &row.1),
            if row.0 == job_id {
                INBOUND_DELIVERY_CREATED
            } else {
                INBOUND_DELIVERY_DUPLICATE
            },
        )
        .await?;
        if row.0 == job_id {
            crate::api::handlers::jobs::enforce_active_jobs_on(&mut tx, &org_id, 1).await?;
        }
        tx.commit().await?;
        Ok(row)
    }
    .await;

    let (returned_id, returned_queue, returned_status): (String, String, String) =
        match insert_result {
            Ok(row) => row,
            Err(e) => {
                // No job exists, so the slot we reserved would be lost quota forever.
                if quota_reserved {
                    if let Err(refund_err) = refund_daily_jobs(state.db.pool(), &org_id, 1).await {
                        tracing::warn!(error = %refund_err, org_id = %org_id,
                            "Failed to refund daily job quota after webhook insert failure");
                    }
                }
                return Err(e);
            }
        };

    let created = returned_id == job_id;

    // The insert is an idempotent upsert, so a replayed delivery resolves to the
    // existing job and consumes no new quota. Give the reservation back — Stripe
    // and GitHub retry the same event repeatedly, so keeping it would ratchet the
    // day's counter up on traffic that never created a job.
    if !created && quota_reserved {
        if let Err(e) = refund_daily_jobs(state.db.pool(), &org_id, 1).await {
            tracing::warn!(error = %e, org_id = %org_id,
                "Failed to refund daily job quota for deduplicated webhook delivery");
        }
    }

    if created {
        // Quota was already accounted for by the reservation above.
        state.metrics.jobs_enqueued.inc();

        state.outgoing_webhooks.spawn_dispatch(
            org_id.clone(),
            "job.created".to_string(),
            returned_id.clone(),
            serde_json::json!({
                "job_id": returned_id,
                "queue_name": request.queue_name,
                "priority": priority,
                "status": "pending",
                "source": "incoming_webhook",
            }),
        );
    }

    // Publish to Redis with org context to prevent cross-tenant leakage
    if let Some(ref cache) = state.cache {
        let _ = cache
            .publish(
                &format!("org:{}:queue:{}", org_id, request.queue_name),
                &returned_id,
            )
            .await;
    }

    Ok(Json(CustomWebhookResponse {
        job_id: returned_id,
        queue_name: returned_queue,
        status: returned_status,
    }))
}

/// The inbound webhook log: recent requests to `POST /webhooks/{org_id}/custom`
/// that were accepted, newest first.
///
/// GET /api/v1/webhooks/deliveries?limit=&offset=&status=&since=&queue_name=
///
/// Organization-wide, so unrestricted keys only (a queue-scoped key would see
/// other queues' traffic). Entries carry neither the stored payload nor any
/// signature; the webhook token is never stored at all. The body is a bare
/// array; the `X-Has-More` header says whether another page follows, as on
/// `GET /jobs` (one row past `limit` is read to tell).
pub async fn list_deliveries(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Query(query): Query<ListInboundDeliveriesQuery>,
) -> AppResult<impl IntoResponse> {
    require_unrestricted_key(&ctx, "read the inbound webhook log")?;
    let filter = query.filter().map_err(AppError::Validation)?;

    let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
        "SELECT id, provider, event_type, matched_queue, job_id, status, created_at \
         FROM webhook_deliveries WHERE organization_id = ",
    );
    qb.push_bind(&ctx.organization_id);
    if let Some(status) = filter.status {
        qb.push(" AND status = ");
        qb.push_bind(status);
    }
    if let Some(since) = filter.since {
        qb.push(" AND created_at >= ");
        qb.push_bind(since);
    }
    if let Some(queue) = &filter.queue_name {
        qb.push(" AND matched_queue = ");
        qb.push_bind(queue);
    }
    // `id` breaks ties, so paging never repeats or skips an entry received in
    // the same instant as another.
    qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
    qb.push_bind(filter.limit + 1);
    qb.push(" OFFSET ");
    qb.push_bind(filter.offset);

    let deliveries: Vec<WebhookDeliverySummary> =
        qb.build_query_as().fetch_all(state.db.pool()).await?;
    let (deliveries, has_more) = split_page(deliveries, filter.limit);
    Ok(paged(deliveries, has_more))
}

/// Constant-time string comparison to prevent timing attacks
///
/// The early return on length mismatch leaks timing information.
/// We now use a proper constant-time comparison that doesn't reveal length.
fn constant_time_compare(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;

    // If lengths differ, the signatures are definitely different
    // But we still do constant-time work to not leak the length difference
    let len_eq = a.len() == b.len();

    // Pad shorter string to match longer one (constant time padding)
    let max_len = a.len().max(b.len());
    let a_bytes: Vec<u8> = a
        .bytes()
        .chain(std::iter::repeat(0u8))
        .take(max_len)
        .collect();
    let b_bytes: Vec<u8> = b
        .bytes()
        .chain(std::iter::repeat(0u8))
        .take(max_len)
        .collect();

    // Constant-time byte comparison
    let bytes_eq = a_bytes.ct_eq(&b_bytes).into();

    // Both length and content must match
    len_eq && bytes_eq
}

/// Require an incoming webhook token.
///
/// Returns Authentication error if:
/// - No token is configured for the org (misconfiguration)
/// - Token header is missing
/// - Token does not match
fn require_webhook_token(
    configured_token: Option<&str>,
    provided_token: Option<&str>,
) -> AppResult<()> {
    let Some(expected) = configured_token else {
        // Do not allow public ingestion; force token configuration via dashboard/API.
        return Err(AppError::Authentication(
            "Webhook token is not configured for this organization".to_string(),
        ));
    };

    match provided_token {
        Some(provided) if constant_time_compare(provided, expected) => Ok(()),
        _ => Err(AppError::Authentication(
            "Invalid or missing X-Webhook-Token".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_compare() {
        assert!(constant_time_compare("abc", "abc"));
        assert!(!constant_time_compare("abc", "abd"));
        assert!(!constant_time_compare("abc", "abcd"));
    }

    #[test]
    fn test_require_webhook_token_requires_configured_token() {
        let err = require_webhook_token(None, Some("whk_x")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.to_lowercase().contains("not configured"));
    }

    #[test]
    fn test_require_webhook_token_requires_header() {
        let err = require_webhook_token(Some("whk_expected"), None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.to_lowercase().contains("missing"));
    }

    #[test]
    fn test_require_webhook_token_rejects_wrong_token() {
        let err = require_webhook_token(Some("whk_expected"), Some("whk_wrong")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.to_lowercase().contains("invalid"));
    }

    #[test]
    fn test_require_webhook_token_accepts_correct_token() {
        require_webhook_token(Some("whk_expected"), Some("whk_expected")).unwrap();
    }

    #[test]
    fn test_custom_webhook_response_json_matches_openapi() {
        let json = serde_json::to_value(&CustomWebhookResponse {
            job_id: "job_1".to_string(),
            queue_name: "payments".to_string(),
            status: "pending".to_string(),
        })
        .unwrap();
        assert_eq!(json["job_id"], "job_1");
        assert_eq!(json["queue_name"], "payments");
        assert_eq!(json["status"], "pending");
    }
}
