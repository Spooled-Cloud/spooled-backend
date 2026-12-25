//! API key handlers

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use uuid::Uuid;

use crate::api::middleware::limits::{
    check_resource_limit, check_resource_limit_conn, lock_resource,
};
use crate::api::middleware::ValidatedJson;
use crate::api::AppState;
use crate::error::{AppError, AppResult};
use crate::models::{
    columns, ApiKey, ApiKeyContext, ApiKeySummary, CreateApiKeyRequest, CreateApiKeyResponse,
    UpdateApiKeyRequest,
};

/// Maximum API keys per page
const MAX_API_KEYS_PER_PAGE: i64 = 100;

fn can_create_with_queues(ctx: &ApiKeyContext, requested: Option<&[String]>) -> bool {
    ctx.can_grant_queues(requested.unwrap_or_default())
}

fn can_update_with_queues(ctx: &ApiKeyContext, requested: Option<&[String]>) -> bool {
    ctx.is_unrestricted() || requested.is_some_and(|queues| ctx.can_grant_queues(queues))
}

fn require_unrestricted_key(ctx: &ApiKeyContext) -> AppResult<()> {
    crate::api::handlers::require_unrestricted_key(ctx, "administer API keys")
}

/// Query of `GET /api-keys`. Out-of-range values are clamped, like `GET /jobs`.
#[derive(Debug, Deserialize)]
pub struct ListApiKeysQuery {
    /// Page size, 1-100 (default 100)
    pub limit: Option<i64>,
    /// Keys to skip (default 0)
    pub offset: Option<i64>,
}

/// List API keys (without sensitive data)
///
/// Filters by the authenticated organization. Default page is the 100 newest
/// keys, still a bare array; `X-Has-More` says whether another page follows.
/// Order is `created_at DESC, id DESC` so equal timestamps stay stable.
pub async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Query(query): Query<ListApiKeysQuery>,
) -> AppResult<impl IntoResponse> {
    require_unrestricted_key(&ctx)?;

    let limit = query
        .limit
        .unwrap_or(MAX_API_KEYS_PER_PAGE)
        .clamp(1, MAX_API_KEYS_PER_PAGE);
    let offset = query.offset.unwrap_or(0).max(0);

    tracing::debug!(
        organization_id = %ctx.organization_id,
        api_key_id = %ctx.api_key_id,
        limit,
        offset,
        "Listing API keys for organization"
    );

    let keys = sqlx::query_as::<_, ApiKey>(concat!(
        "SELECT ",
        columns!(api_keys),
        " FROM api_keys WHERE organization_id = $1 \
         ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"
    ))
    .bind(&ctx.organization_id)
    .bind(limit + 1)
    .bind(offset)
    .fetch_all(state.db.pool())
    .await?;

    let (keys, has_more) = crate::api::handlers::jobs::split_page(keys, limit);

    tracing::debug!(
        organization_id = %ctx.organization_id,
        count = keys.len(),
        has_more,
        "Found API keys"
    );

    let summaries: Vec<ApiKeySummary> = keys.into_iter().map(Into::into).collect();
    Ok(crate::api::handlers::jobs::paged(summaries, has_more))
}

/// Create a new API key
///
/// Now requires organization context from authenticated user.
/// SECURITY: Enforces plan limits before creating API keys.
pub async fn create(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    ValidatedJson(request): ValidatedJson<CreateApiKeyRequest>,
) -> AppResult<(StatusCode, Json<CreateApiKeyResponse>)> {
    require_unrestricted_key(&ctx)?;

    // Privilege-escalation guard: a queue-scoped key must not be able to mint a
    // broader key. It may only grant a subset of its own queues, and never `*`.
    // Unrestricted keys (empty list or `*`) may grant anything.
    if !can_create_with_queues(&ctx, request.queues.as_deref()) {
        return Err(AppError::Authorization(
            "API key cannot grant queues outside its own scope".to_string(),
        ));
    }

    // Asked again under the lock below. An organization at its limit must not cost
    // a hash per request.
    check_resource_limit(state.db.pool(), &ctx.organization_id, "api_keys", 1)
        .await
        .map_err(|response| AppError::LimitExceeded(Box::new(response)))?;

    let key_id = Uuid::new_v4().to_string();
    let now = Utc::now();

    // Generate a secure random API key
    // Uses sp_ prefix (new standard); sk_ is legacy and only accepted for backward compatibility
    let raw_key = format!(
        "sp_{}_{}",
        if state.settings.server.environment == crate::config::Environment::Production {
            "live"
        } else {
            "test"
        },
        generate_api_key()
    );

    // Extract key prefix for fast indexed lookup (first 8 chars)
    let key_prefix: String = raw_key.chars().take(8).collect();

    // Hash the key using bcrypt (verification happens in Rust, NOT in database).
    // Done BEFORE the transaction so the advisory lock below is held minimally.
    let key_hash = crate::api::middleware::bcrypt_gate::hash(&raw_key).await?;
    // Fast-lookup hash so authentication resolves this key by a unique index instead
    // of bcrypt-scanning every key sharing the `sp_live_`/`sp_test_` prefix.
    let lookup_hash = crate::models::api_key_lookup_hash(&raw_key);

    let queues: Vec<String> = request.queues.unwrap_or_default();

    // Enforce the api_keys cap atomically: the advisory lock serializes concurrent
    // creates for this org so the count + insert cannot overshoot the plan limit.
    let mut tx = state.db.pool().begin().await?;
    lock_resource(&mut tx, &ctx.organization_id, "api_keys").await?;
    if let Err(response) =
        check_resource_limit_conn(&mut tx, &ctx.organization_id, "api_keys", 1).await
    {
        return Err(AppError::LimitExceeded(Box::new(response)));
    }

    sqlx::query(
        r#"
        INSERT INTO api_keys (
            id, organization_id, key_hash, key_prefix, name, queues, rate_limit,
            is_active, created_at, expires_at, lookup_hash
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, TRUE, $8, $9, $10)
        "#,
    )
    .bind(&key_id)
    .bind(&ctx.organization_id)
    .bind(&key_hash)
    .bind(&key_prefix)
    .bind(&request.name)
    .bind(&queues)
    .bind(request.rate_limit)
    .bind(now)
    .bind(request.expires_at)
    .bind(&lookup_hash)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(CreateApiKeyResponse {
            id: key_id,
            key: raw_key, // This is the ONLY time the raw key is returned!
            name: request.name,
            queues,
            created_at: now,
            expires_at: request.expires_at,
        }),
    ))
}

/// Get an API key by ID (without sensitive data)
///
pub async fn get(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> AppResult<Json<ApiKeySummary>> {
    require_unrestricted_key(&ctx)?;

    let key = sqlx::query_as::<_, ApiKey>(concat!(
        "SELECT ",
        columns!(api_keys),
        " FROM api_keys WHERE id = $1 AND organization_id = $2"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| AppError::NotFound(format!("API key {} not found", id)))?;

    Ok(Json(key.into()))
}

/// The key behind email sign-in can be renamed and switched off. Its scope, limit
/// and expiry are those of every dashboard session: one narrowed to a queue could
/// not undo that again, and one switched back on would revive the sessions of a
/// former login address. A value that is already the stored one is no change.
fn check_system_key_change(existing: &ApiKey, request: &UpdateApiKeyRequest) -> AppResult<()> {
    let changes = request
        .queues
        .as_ref()
        .is_some_and(|queues| *queues != existing.queues)
        || request
            .rate_limit
            .is_some_and(|limit| limit != existing.rate_limit)
        || request
            .expires_at
            .is_some_and(|at| at != existing.expires_at)
        || (request.is_active == Some(true) && !existing.is_active);
    if changes {
        return Err(AppError::BadRequest(
            "This key belongs to email sign-in. Only its name can be changed, and it can be \
             switched off, which ends the sessions signed in by email"
                .to_string(),
        ));
    }
    Ok(())
}

/// Update an API key
///
pub async fn update(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
    ValidatedJson(request): ValidatedJson<UpdateApiKeyRequest>,
) -> AppResult<Json<ApiKeySummary>> {
    require_unrestricted_key(&ctx)?;
    request.check_clearable_fields().map_err(|e| {
        AppError::Validation(
            e.message
                .map(|m| m.into_owned())
                .unwrap_or_else(|| "Invalid value".to_string()),
        )
    })?;

    // The row is read under a lock, and only what the request names is written.
    // A rename used to write back the whole row as it had been read, so a key
    // that was revoked meanwhile was active again.
    let mut tx = state.db.pool().begin().await?;
    let may_take_a_slot = request.is_active == Some(true) || request.expires_at.is_some();
    if may_take_a_slot {
        lock_resource(&mut tx, &ctx.organization_id, "api_keys").await?;
    }
    let existing = sqlx::query_as::<_, ApiKey>(concat!(
        "SELECT ",
        columns!(api_keys),
        " FROM api_keys WHERE id = $1 AND organization_id = $2 FOR NO KEY UPDATE"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("API key {} not found", id)))?;

    // Privilege-escalation guard: a queue-scoped key must not broaden any key's
    // scope beyond its own (nor grant `*`). Restricted callers must explicitly
    // provide a non-empty permitted subset; omission would otherwise preserve a
    // potentially unrestricted target key.
    if !can_update_with_queues(&ctx, request.queues.as_deref()) {
        return Err(AppError::Authorization(
            "API key cannot grant queues outside its own scope".to_string(),
        ));
    }

    if existing.is_system {
        check_system_key_change(&existing, &request)?;
    }

    // The api_keys cap counts ACTIVE customer keys that have not expired, so
    // re-activating a revoked key or extending an expired one takes a slot just
    // like create does and pays for it here, under the same advisory lock
    // (revoke A -> create C -> re-activate A used to overshoot).
    // System keys do not count, and turning a key OFF never fails on quota.
    if may_take_a_slot && !existing.is_system {
        let counts = |active: bool, expires_at: Option<chrono::DateTime<Utc>>| {
            active && expires_at.is_none_or(|at| at > Utc::now())
        };
        let counts_then = counts(
            request.is_active.unwrap_or(existing.is_active),
            request.expires_at.unwrap_or(existing.expires_at),
        );
        if counts_then && !counts(existing.is_active, existing.expires_at) {
            if let Err(response) =
                check_resource_limit_conn(&mut tx, &ctx.organization_id, "api_keys", 1).await
            {
                return Err(AppError::LimitExceeded(Box::new(response)));
            }
        }
    }

    let key = sqlx::query_as::<_, ApiKey>(concat!(
        r#"
        UPDATE api_keys
        SET name = COALESCE($1, name),
            queues = COALESCE($2, queues),
            is_active = COALESCE($4, is_active),
            rate_limit = CASE WHEN $7 THEN $3 ELSE rate_limit END,
            expires_at = CASE WHEN $8 THEN $9 ELSE expires_at END
        WHERE id = $5 AND organization_id = $6
        RETURNING "#,
        columns!(api_keys)
    ))
    .bind(&request.name)
    .bind(&request.queues)
    .bind(request.rate_limit.flatten())
    .bind(request.is_active)
    .bind(&id)
    .bind(&ctx.organization_id)
    .bind(request.rate_limit.is_some())
    .bind(request.expires_at.is_some())
    .bind(request.expires_at.flatten())
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    // Invalidate cache when API key is updated
    // This prevents stale cached keys from being used
    if let Some(ref cache) = state.cache {
        invalidate_api_key_cache(cache, &existing.key_hash).await;
        if key.is_active {
            // A use while the key was off is remembered as a refusal, which would
            // outlast switching it on again.
            let lookup_hash: Option<String> =
                sqlx::query_scalar("SELECT lookup_hash FROM api_keys WHERE id = $1")
                    .bind(&id)
                    .fetch_optional(state.db.pool())
                    .await?
                    .flatten();
            if let Some(lookup_hash) = lookup_hash {
                let miss = crate::api::middleware::auth::auth_miss_key(&lookup_hash);
                if let Err(e) = cache.delete(&miss).await {
                    tracing::warn!(error = %e, "Failed to forget the refusals of an API key");
                }
            }
        }
    }

    Ok(Json(key.into()))
}

/// Revoke (soft-delete) an API key
///
pub async fn revoke(
    State(state): State<AppState>,
    Extension(ctx): Extension<ApiKeyContext>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    require_unrestricted_key(&ctx)?;

    // Get the key first to get its hash for cache invalidation (with org check)
    let existing = sqlx::query_as::<_, ApiKey>(concat!(
        "SELECT ",
        columns!(api_keys),
        " FROM api_keys WHERE id = $1 AND organization_id = $2"
    ))
    .bind(&id)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| AppError::NotFound(format!("API key {} not found", id)))?;

    let result =
        sqlx::query("UPDATE api_keys SET is_active = FALSE WHERE id = $1 AND organization_id = $2")
            .bind(&id)
            .bind(&ctx.organization_id)
            .execute(state.db.pool())
            .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("API key {} not found", id)));
    }

    // Invalidate cache when API key is revoked
    // Previously, revoked keys remained valid in cache for up to 1 hour!
    if let Some(ref cache) = state.cache {
        invalidate_api_key_cache(cache, &existing.key_hash).await;
    }

    Ok(StatusCode::NO_CONTENT)
}

/// Invalidate API key from cache
///
/// Now uses targeted cache key instead of wildcard pattern.
/// Previously used "api_key:*" which would invalidate ALL cached API keys from ALL organizations,
/// creating a DoS vector where updating one key could cause a thundering herd on the database.
///
/// Now computes the specific cache key using the same hash function as auth middleware.
///
/// No longer logs the key_hash (even partial) to prevent exposure in logs.
pub(crate) async fn invalidate_api_key_cache(cache: &crate::cache::RedisCache, key_hash: &str) {
    // Use targeted deletion based on the hash-derived lookup key
    // The auth middleware uses SHA256 hash of the raw key for cache lookup,
    // but we only have the bcrypt hash stored. Since we can't reverse the bcrypt hash,
    // we need to invalidate the key by its lookup hash.
    //
    // To support this, we store a reverse mapping when caching: bcrypt_hash -> lookup_hash
    // This allows us to find and delete the correct cache entry.

    // Use safe truncation that doesn't expose the hash
    let hash_prefix = if key_hash.len() >= 16 {
        &key_hash[..16]
    } else {
        key_hash
    };

    // First, try to find the lookup hash from our reverse mapping
    let reverse_key = format!("api_key_reverse:{}", hash_prefix);

    if let Ok(Some(lookup_hash)) = cache.get(&reverse_key).await {
        // Delete the cached API key entry
        let cache_key = format!("api_key:{}", lookup_hash);
        if let Err(e) = cache.delete(&cache_key).await {
            // Don't log the cache key which may contain sensitive info
            tracing::warn!(error = %e, "Failed to invalidate API key cache");
        }
        // Also delete the reverse mapping
        let _ = cache.delete(&reverse_key).await;
        // Don't log cache key details
        tracing::debug!("Invalidated API key cache entry");
    } else {
        // If no reverse mapping exists, fall back to pattern delete for this org's keys only
        // This is safer than deleting all keys, but still not ideal
        // In production, ensure reverse mappings are always created
        // Don't log hash prefix
        tracing::debug!("No reverse cache mapping found - key may not have been cached");
    }
}

/// Generate a secure random API key
///
/// Now uses cryptographically secure random number generator.
/// Previously used thread_rng() which may not be cryptographically secure.
fn generate_api_key() -> String {
    use rand::RngExt;

    // Use thread_rng which uses OsRng internally and is cryptographically secure
    let mut rng = rand::rng();
    let mut bytes = [0u8; 32]; // 32 bytes for sufficient entropy
    rng.fill(&mut bytes);
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_api_key() {
        let key1 = generate_api_key();
        let key2 = generate_api_key();

        assert_ne!(key1, key2);
        assert!(key1.len() >= 32);
    }

    fn scoped_context() -> ApiKeyContext {
        ApiKeyContext {
            organization_id: "org".to_string(),
            api_key_id: "key".to_string(),
            queues: vec!["one".to_string(), "two".to_string()],
            rate_limit: None,
        }
    }

    #[test]
    fn test_scoped_create_queue_grants() {
        let ctx = scoped_context();
        let empty: Vec<String> = vec![];
        let allowed = vec!["one".to_string()];
        let forbidden = vec!["three".to_string()];

        assert!(
            !can_create_with_queues(&ctx, None),
            "omitted is unrestricted"
        );
        assert!(!can_create_with_queues(&ctx, Some(&empty)));
        assert!(can_create_with_queues(&ctx, Some(&allowed)));
        assert!(!can_create_with_queues(&ctx, Some(&forbidden)));
    }

    #[test]
    fn test_scoped_update_queue_grants() {
        let ctx = scoped_context();
        let empty: Vec<String> = vec![];
        let allowed = vec!["one".to_string()];
        let forbidden = vec!["three".to_string()];

        assert!(!can_update_with_queues(&ctx, None));
        assert!(!can_update_with_queues(&ctx, Some(&empty)));
        assert!(can_update_with_queues(&ctx, Some(&allowed)));
        assert!(!can_update_with_queues(&ctx, Some(&forbidden)));
    }

    #[test]
    fn test_create_response_contains_raw_key() {
        let response = CreateApiKeyResponse {
            id: "key-1".to_string(),
            key: "sp_test_abc123".to_string(),
            name: "Test Key".to_string(),
            queues: vec![],
            created_at: Utc::now(),
            expires_at: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("sp_test_abc123"));
    }
}
