//! Admin API handlers
//!
//! Platform administration endpoints for managing organizations,
//! viewing usage, and configuring plans.
//!
//! All endpoints require X-Admin-Key header authentication.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api::handlers::billing::{
    cancel_subscription_before_org_delete, forget_operator_plan, not_deleted, read_paid_plan,
    reconcile_org_from_subscription_id, remember_operator_plan, DELETE_ATTEMPTS,
};
use crate::api::middleware::limits::{
    get_resource_counts, get_usage_info, ResourceCounts, UsageInfo,
};
use crate::api::middleware::plan_rate_limit::invalidate_org_rate_limits;
use crate::api::AppState;
use crate::config::PlanLimits;
use crate::deletions::Deleted;
use crate::error::{AppError, AppResult};
use crate::models::{columns, Organization};

// ============================================================================
// Organizations List
// ============================================================================

/// Query parameters for listing organizations
#[derive(Debug, Deserialize)]
pub struct ListOrgsQuery {
    /// Filter by plan tier
    pub plan_tier: Option<String>,
    /// Search by name or slug
    pub search: Option<String>,
    /// Pagination limit (default: 50, max: 100)
    pub limit: Option<i64>,
    /// Pagination offset
    pub offset: Option<i64>,
    /// Sort by field (default: created_at)
    pub sort_by: Option<String>,
    /// Sort order (asc/desc, default: desc)
    pub sort_order: Option<String>,
}

/// Organization with usage stats for admin view
#[derive(Debug, Serialize)]
pub struct AdminOrganization {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub plan_tier: String,
    pub billing_email: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub usage: AdminUsageStats,
}

/// Summary usage stats for list view
#[derive(Debug, Serialize)]
pub struct AdminUsageStats {
    pub jobs_today: u64,
    pub active_jobs: u64,
    pub queues: u64,
    pub workers: u64,
    pub api_keys: u64,
}

impl From<ResourceCounts> for AdminUsageStats {
    fn from(counts: ResourceCounts) -> Self {
        Self {
            jobs_today: counts.jobs_today,
            active_jobs: counts.active_jobs,
            queues: counts.queues,
            workers: counts.workers,
            api_keys: counts.api_keys,
        }
    }
}

/// Response for listing organizations
#[derive(Debug, Serialize)]
pub struct ListOrgsResponse {
    pub organizations: Vec<AdminOrganization>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

/// List all organizations with usage stats
///
/// GET /api/v1/admin/organizations
///
/// SECURITY: Uses parameterized queries to prevent SQL injection.
/// Sort fields are validated against an allowlist.
pub async fn list_organizations(
    State(state): State<AppState>,
    Query(query): Query<ListOrgsQuery>,
) -> AppResult<Json<ListOrgsResponse>> {
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let offset = query.offset.unwrap_or(0).max(0);

    // Validate sort fields against allowlist to prevent SQL injection
    // An unknown value is a 400, not a silent fallback: a caller sorting by a
    // field that does not exist would otherwise read created_at order as theirs.
    let sort_by = match query.sort_by.as_deref().unwrap_or("created_at") {
        "name" => "name",
        "slug" => "slug",
        "plan_tier" => "plan_tier",
        "updated_at" => "updated_at",
        "created_at" => "created_at",
        other => {
            return Err(AppError::Validation(format!(
            "Invalid sort_by '{}'. Must be one of: created_at, updated_at, name, slug, plan_tier",
            other
        )))
        }
    };
    let sort_order = match query
        .sort_order
        .as_deref()
        .unwrap_or("desc")
        .to_lowercase()
        .as_str()
    {
        "asc" => "ASC",
        "desc" => "DESC",
        other => {
            return Err(AppError::Validation(format!(
                "Invalid sort_order '{}'. Must be asc or desc",
                other
            )))
        }
    };

    // An unknown plan is a 400 as well: ignoring it listed every organization.
    let valid_plans = ["free", "starter", "pro", "enterprise", "deleted"];
    let plan_tier_filter = query
        .plan_tier
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(str::to_lowercase);
    if let Some(plan) = plan_tier_filter
        .as_deref()
        .filter(|p| !valid_plans.contains(p))
    {
        return Err(AppError::Validation(format!(
            "Invalid plan_tier '{plan}'. Must be one of: {}",
            valid_plans.join(", ")
        )));
    }

    // Sanitize search query - remove SQL wildcards and limit length
    let search_filter = query
        .search
        .as_ref()
        .map(|s| {
            s.chars()
                .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_')
                .take(100)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty());

    // Use parameterized queries based on filter combination
    // This is more verbose but completely safe from SQL injection
    // sort_by and sort_order are validated to allowlisted literals above, so
    // interpolating them is injection-safe. One ORDER BY fragment fixes every
    // filter combination (previously only name/created_at were honored outside
    // the plan+search case, so slug/plan_tier/updated_at were silently ignored).
    // `id` orders rows that tie, or a page could repeat some and skip others.
    let order_clause = format!("ORDER BY {sort_by} {sort_order}, id {sort_order}");

    let (orgs, total): (Vec<Organization>, i64) = match (&plan_tier_filter, &search_filter) {
        (Some(plan), Some(search)) => {
            let search_pattern = format!("%{}%", search);
            let count: (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM organizations WHERE plan_tier = $1 AND (name ILIKE $2 OR slug ILIKE $2)",
            )
            .bind(plan)
            .bind(&search_pattern)
            .fetch_one(state.db.pool())
            .await?;
            let orgs = sqlx::query_as::<_, Organization>(sqlx::AssertSqlSafe(format!(
                concat!("SELECT ", columns!(organizations), " FROM organizations WHERE plan_tier = $1 AND (name ILIKE $2 OR slug ILIKE $2) {} LIMIT $3 OFFSET $4"),
                order_clause
            )))
            .bind(plan)
            .bind(&search_pattern)
            .bind(limit)
            .bind(offset)
            .fetch_all(state.db.pool())
            .await?;
            (orgs, count.0)
        }
        (Some(plan), None) => {
            let count: (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM organizations WHERE plan_tier = $1")
                    .bind(plan)
                    .fetch_one(state.db.pool())
                    .await?;
            let orgs = sqlx::query_as::<_, Organization>(sqlx::AssertSqlSafe(format!(
                concat!(
                    "SELECT ",
                    columns!(organizations),
                    " FROM organizations WHERE plan_tier = $1 {} LIMIT $2 OFFSET $3"
                ),
                order_clause
            )))
            .bind(plan)
            .bind(limit)
            .bind(offset)
            .fetch_all(state.db.pool())
            .await?;
            (orgs, count.0)
        }
        (None, Some(search)) => {
            let search_pattern = format!("%{}%", search);
            let count: (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM organizations WHERE name ILIKE $1 OR slug ILIKE $1",
            )
            .bind(&search_pattern)
            .fetch_one(state.db.pool())
            .await?;
            let orgs = sqlx::query_as::<_, Organization>(sqlx::AssertSqlSafe(format!(
                concat!("SELECT ", columns!(organizations), " FROM organizations WHERE name ILIKE $1 OR slug ILIKE $1 {} LIMIT $2 OFFSET $3"),
                order_clause
            )))
            .bind(&search_pattern)
            .bind(limit)
            .bind(offset)
            .fetch_all(state.db.pool())
            .await?;
            (orgs, count.0)
        }
        (None, None) => {
            let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM organizations")
                .fetch_one(state.db.pool())
                .await?;
            let orgs = sqlx::query_as::<_, Organization>(sqlx::AssertSqlSafe(format!(
                concat!(
                    "SELECT ",
                    columns!(organizations),
                    " FROM organizations {} LIMIT $1 OFFSET $2"
                ),
                order_clause
            )))
            .bind(limit)
            .bind(offset)
            .fetch_all(state.db.pool())
            .await?;
            (orgs, count.0)
        }
    };

    // Fetch usage for each org
    let mut admin_orgs = Vec::with_capacity(orgs.len());
    for org in orgs {
        // An error, not zeros: they would read as an idle organization.
        let usage = get_resource_counts(state.db.pool(), &org.id).await?;

        admin_orgs.push(AdminOrganization {
            id: org.id,
            name: org.name,
            slug: org.slug,
            plan_tier: org.plan_tier,
            billing_email: org.billing_email,
            created_at: org.created_at,
            updated_at: org.updated_at,
            usage: usage.into(),
        });
    }

    Ok(Json(ListOrgsResponse {
        organizations: admin_orgs,
        total,
        limit,
        offset,
    }))
}

// ============================================================================
// Organization Detail
// ============================================================================

/// Full organization detail with usage info
#[derive(Debug, Serialize)]
pub struct AdminOrganizationDetail {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub plan_tier: String,
    /// An operator set `plan_tier` by hand and it is not the plan the Stripe
    /// subscription pays for, so Stripe events do not change it.
    pub plan_set_by_operator: bool,
    pub billing_email: Option<String>,
    pub settings: serde_json::Value,
    pub custom_limits: Option<serde_json::Value>,
    pub stripe_customer_id: Option<String>,
    pub stripe_subscription_id: Option<String>,
    pub stripe_subscription_status: Option<String>,
    pub stripe_current_period_end: Option<DateTime<Utc>>,
    pub stripe_cancel_at_period_end: Option<bool>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub usage_info: UsageInfo,
    pub api_keys_count: i64,
    pub total_jobs: i64,
    /// Its rows are being deleted; it cannot be restored. Only sent when `true`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deleting: bool,
}

/// Get organization details with full usage info
///
/// GET /api/v1/admin/organizations/:id
pub async fn get_organization(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<AdminOrganizationDetail>> {
    let org: Organization = sqlx::query_as(concat!(
        "SELECT ",
        columns!(organizations),
        " FROM organizations WHERE id = $1"
    ))
    .bind(&id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Organization {} not found", id)))?;

    let usage_info = get_usage_info(state.db.pool(), &id).await?;
    let deleting = org.plan_tier == "deleted" && {
        let mut conn = state.db.pool().acquire().await?;
        crate::deletions::is_being_deleted(&mut conn, &id, None).await?
    };

    let api_keys_count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM api_keys WHERE organization_id = $1")
            .bind(&id)
            .fetch_one(state.db.pool())
            .await?;

    let total_jobs: (i64,) = sqlx::query_as(
        "SELECT COALESCE(total_jobs_created, 0) FROM organization_usage WHERE organization_id = $1",
    )
    .bind(&id)
    .fetch_optional(state.db.pool())
    .await?
    .unwrap_or((0,));

    let plan_set_by_operator: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM operator_plans WHERE organization_id = $1)",
    )
    .bind(&id)
    .fetch_one(state.db.pool())
    .await?;

    Ok(Json(AdminOrganizationDetail {
        id: org.id,
        name: org.name,
        slug: org.slug,
        plan_tier: org.plan_tier,
        plan_set_by_operator,
        billing_email: org.billing_email,
        settings: org.settings,
        custom_limits: org.custom_limits,
        stripe_customer_id: org.stripe_customer_id,
        stripe_subscription_id: org.stripe_subscription_id,
        stripe_subscription_status: org.stripe_subscription_status,
        stripe_current_period_end: org.stripe_current_period_end,
        stripe_cancel_at_period_end: org.stripe_cancel_at_period_end,
        created_at: org.created_at,
        updated_at: org.updated_at,
        usage_info,
        api_keys_count: api_keys_count.0,
        total_jobs: total_jobs.0,
        deleting,
    }))
}

// ============================================================================
// Update Organization
// ============================================================================

/// Request to update organization (admin)
///
/// An unknown field is refused (422): an operator who sends one must not read a
/// success and believe it was applied.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateOrgRequest {
    /// New display name (3-100 characters)
    pub name: Option<String>,
    /// Sent by some clients. `true` is accepted for an organization that is not
    /// deleted; there is no suspended state, so `false` is refused.
    pub is_active: Option<bool>,
    /// New plan tier
    pub plan_tier: Option<String>,
    /// New billing email
    pub billing_email: Option<String>,
    /// New settings (merged with existing)
    pub settings: Option<serde_json::Value>,
    /// Custom limit overrides (omit to keep current; null or empty object to reset to plan defaults)
    #[serde(default, deserialize_with = "crate::models::double_option")]
    pub custom_limits: Option<Option<serde_json::Value>>,
    /// Stripe customer ID (omit to keep current; set to null to clear)
    #[serde(default, deserialize_with = "crate::models::double_option")]
    pub stripe_customer_id: Option<Option<String>>,
    /// Stripe subscription ID (omit to keep current; set to null to clear)
    #[serde(default, deserialize_with = "crate::models::double_option")]
    pub stripe_subscription_id: Option<Option<String>>,
}

/// Update organization plan or settings
///
/// PATCH /api/v1/admin/organizations/:id
pub async fn update_organization(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<UpdateOrgRequest>,
) -> AppResult<Json<Organization>> {
    if let Some(ref name) = request.name {
        if !(3..=100).contains(&name.chars().count()) {
            return Err(AppError::Validation(
                "Name must be 3-100 characters".to_string(),
            ));
        }
    }
    if let Some(ref email) = request.billing_email {
        check_billing_email(email)?;
    }
    if request.is_active == Some(false) {
        return Err(AppError::Validation(
            "is_active: an organization cannot be suspended. DELETE it without hard_delete to stop \
             it and keep its data; setting plan_tier restores it"
                .to_string(),
        ));
    }

    // Validate plan tier if provided
    if let Some(ref tier) = request.plan_tier {
        let valid_tiers = ["free", "starter", "pro", "enterprise"];
        if !valid_tiers.contains(&tier.to_lowercase().as_str()) {
            return Err(AppError::Validation(format!(
                "Invalid plan tier: {}. Must be one of: {}",
                tier,
                valid_tiers.join(", ")
            )));
        }
    }

    // custom_limits used to be stored as any JSON: the limit checks ignored a bad
    // value, but the retention sweep read it raw, so one string or negative number
    // stopped retention for every org or purged that org's completed jobs.
    // Null / {} (reset) is handled below and needs no check.
    if let Some(Some(ref limits)) = request.custom_limits {
        if !limits.is_null() {
            crate::config::plans::validate_custom_limits(limits).map_err(AppError::Validation)?;
        }
    }

    let paid_plan = match request.plan_tier {
        Some(_) => read_paid_plan(&state, &id).await?,
        None => None,
    };

    // Read under a lock and written in the same transaction: a Stripe event or a
    // change by the organization in between was overwritten with the old values.
    let mut tx = state.db.pool().begin().await?;
    let existing: Organization = sqlx::query_as(concat!(
        "SELECT ",
        columns!(organizations),
        " FROM organizations WHERE id = $1 FOR NO KEY UPDATE"
    ))
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Organization {} not found", id)))?;

    if request.is_active == Some(true)
        && existing.plan_tier == "deleted"
        && request.plan_tier.is_none()
    {
        return Err(AppError::Validation(
            "is_active: the organization is deleted. Set plan_tier to restore it".to_string(),
        ));
    }

    if let Some(ref email) = request.billing_email {
        if crate::api::handlers::organizations::billing_email_taken(&mut *tx, email, Some(&id))
            .await?
        {
            return Err(AppError::Conflict(
                "Another organization already uses this billing email; email login resolves \
                 an account by it, so it must be unique"
                    .to_string(),
            ));
        }
    }

    // An operator who names a plan decides it, also over what Stripe says next.
    // Linking another subscription without naming one leaves the plan to Stripe.
    let links_another_subscription = matches!(
        &request.stripe_subscription_id,
        Some(Some(new)) if existing.stripe_subscription_id.as_ref() != Some(new)
    );
    match request.plan_tier.as_deref() {
        Some(tier) => {
            remember_operator_plan(&mut tx, &existing, &tier.to_lowercase(), paid_plan).await?
        }
        None if links_another_subscription => forget_operator_plan(&mut tx, &id).await?,
        None => {}
    }

    let old_plan = existing.plan_tier.clone();
    let old_billing_email = existing.billing_email.clone();
    let old_billing_email_verified = existing.billing_email_verified_at.is_some();
    // Stored lower-case: retention and limits compare plan_tier case-sensitively,
    // so "Pro" from this route silently got free-tier retention.
    let plan_tier = request
        .plan_tier
        .map(|tier| tier.to_lowercase())
        .unwrap_or(existing.plan_tier);
    // An operator setting the address vouches for it, so any admin write of
    // `billing_email` (even re-sending the current one) stores it as verified
    // and drops a change the org still had waiting for its code. Support uses
    // this to enable email login for an org whose address was never confirmed.
    let billing_email_vouched = request.billing_email.is_some();
    let mut billing_email = request
        .billing_email
        .as_deref()
        .map(crate::api::handlers::organizations::normalize_billing_email)
        .or(existing.billing_email);
    let settings = match request.settings {
        Some(incoming) => crate::api::handlers::organizations::preserve_webhook_token(
            &existing.settings,
            incoming,
        )?,
        None => existing.settings,
    };
    let stripe_customer_id = request
        .stripe_customer_id
        .unwrap_or(existing.stripe_customer_id);
    // Reconcile only a subscription id this request sets. Re-reading the stored
    // id applied a canceled subscription's free tier over an explicit plan_tier.
    let subscription_explicitly_set =
        matches!(request.stripe_subscription_id.as_ref(), Some(Some(_)));
    let stripe_subscription_id = request
        .stripe_subscription_id
        .unwrap_or(existing.stripe_subscription_id);
    // custom_limits: absent → keep existing; explicit null or empty object → reset to
    // plan defaults (NULL); any other object → override. The double_option deserializer
    // makes a present `null` reachable as Some(None) instead of collapsing to None.
    let custom_limits = match request.custom_limits {
        None => existing.custom_limits,
        Some(None) => None,
        Some(Some(limits)) if limits.is_null() || limits == serde_json::json!({}) => None,
        Some(Some(limits)) => Some(limits),
    };

    // Replacing a verified billing email must drop the old email-login
    // identity in the same transaction. A same-address re-vouch, or a write
    // that does not touch billing_email, leaves the login alone.
    let email_changed = billing_email_vouched
        && old_billing_email_verified
        && old_billing_email.as_deref().map(|e| e.to_lowercase())
            != billing_email.as_deref().map(|e| e.to_lowercase());
    // Restoring a soft-deleted org keeps its verified billing email. If a live
    // org took that address in the meantime, two live verified rows would share
    // it and email login would pick one of them. Drop it on the restored org.
    let restoring = old_plan == "deleted" && plan_tier != "deleted";
    let mut drop_verified_email = false;
    if restoring && !billing_email_vouched {
        if let Some(email) = billing_email.as_deref() {
            if old_billing_email_verified
                && crate::api::handlers::organizations::billing_email_taken(
                    &mut *tx,
                    email,
                    Some(&id),
                )
                .await?
            {
                drop_verified_email = true;
                billing_email = None;
            }
        }
    }
    let mut updated: Organization = sqlx::query_as(concat!(
        r#"
        UPDATE organizations
        SET
            plan_tier = $1,
            billing_email = $2,
            billing_email_verified_at = CASE
                WHEN $9 THEN NULL
                WHEN $8 THEN NOW()
                ELSE billing_email_verified_at
            END,
            pending_billing_email = CASE
                WHEN $8 OR $9 THEN NULL
                ELSE pending_billing_email
            END,
            settings = $3,
            custom_limits = $4,
            stripe_customer_id = $5,
            stripe_subscription_id = $6,
            -- The status of the subscription before says nothing about this one: a
            -- leftover `canceled` kept a later delete from cancelling it.
            stripe_subscription_status = CASE
                WHEN $11 THEN NULL
                ELSE stripe_subscription_status
            END,
            name = COALESCE($10, name),
            updated_at = NOW()
        WHERE id = $7
        RETURNING "#,
        columns!(organizations)
    ))
    .bind(&plan_tier)
    .bind(&billing_email)
    .bind(&settings)
    .bind(&custom_limits)
    .bind(&stripe_customer_id)
    .bind(&stripe_subscription_id)
    .bind(&id)
    .bind(billing_email_vouched)
    .bind(drop_verified_email)
    .bind(&request.name)
    .bind(links_another_subscription)
    .fetch_one(&mut *tx)
    .await
    .map_err(login_email_conflict)?;
    // Asked under the row's lock, which a deletion takes too.
    if restoring && crate::deletions::is_being_deleted(&mut tx, &id, None).await? {
        return Err(AppError::Conflict(
            "The organization is being deleted and cannot be restored".to_string(),
        ));
    }
    let mut revoked_hashes = Vec::new();
    if email_changed {
        if let Some(ref old_email) = old_billing_email {
            revoked_hashes = crate::api::handlers::email_login::revoke_email_login_identity(
                &mut tx, &id, old_email,
            )
            .await?;
        }
    }
    tx.commit().await?;
    if email_changed && old_plan != "deleted" {
        if let Some(old_email) = &old_billing_email {
            crate::api::handlers::email_login::tell_former_login_address(
                &state,
                old_email,
                updated.billing_email.as_deref(),
            );
        }
    }
    if let Some(cache) = state.cache.as_ref() {
        for hash in &revoked_hashes {
            crate::api::handlers::api_keys::invalidate_api_key_cache(cache, hash).await;
        }
    }

    // Best-effort: if this request sets a subscription id, reconcile immediately
    // from Stripe so the org reflects the correct plan_tier/status even if
    // Stripe webhooks were missed (e.g. DB reset). A plan-only patch must not.
    if subscription_explicitly_set {
        if let Some(ref sub_id) = stripe_subscription_id {
            if state.stripe.secret_key.as_ref().is_some() {
                if let Err(e) = reconcile_org_from_subscription_id(&state, &id, sub_id).await {
                    tracing::warn!(
                        org_id = %id,
                        subscription_id = %sub_id,
                        error = %e,
                        "Failed to reconcile org billing after admin update"
                    );
                }
                // Reconcile may have overwritten plan_tier/status from Stripe. Re-read so the
                // response reflects the actual persisted state, not the pre-reconcile snapshot.
                updated = sqlx::query_as(concat!(
                    "SELECT ",
                    columns!(organizations),
                    " FROM organizations WHERE id = $1"
                ))
                .bind(&id)
                .fetch_one(state.db.pool())
                .await?;
            }
        }
    }

    // plan_tier / custom_limits feed the per-org rate-limit bucket, which is
    // cached for 60s. Without this the org keeps its OLD rps/burst for up to a
    // minute after an admin changes its plan — in the downgrade direction that
    // is a minute of unpaid headroom.
    invalidate_org_rate_limits(state.cache.as_ref(), &id).await;

    tracing::info!(
        org_id = %id,
        old_plan = %old_plan,
        new_plan = %plan_tier,
        "Organization updated by admin"
    );

    Ok(Json(updated))
}

// ============================================================================
// Delete Organization
// ============================================================================

/// Delete an organization (soft delete by marking inactive, or hard delete)
///
/// DELETE /api/v1/admin/organizations/:id
pub async fn delete_organization(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DeleteOrgQuery>,
) -> AppResult<Deleted> {
    let mut deleted = None;
    for _ in 0..DELETE_ATTEMPTS {
        // Both soft and hard delete end the customer relationship: stop billing
        // first, and keep the org if the subscription cannot be canceled. Again
        // when a checkout linked another one meanwhile.
        let Some(stopped) = cancel_subscription_before_org_delete(&state, &id).await? else {
            break;
        };

        if query.hard_delete.unwrap_or(false) {
            let (pool, cache) = (state.db.pool_arc(), state.cache.as_ref());
            let announce = state.announcer();
            match crate::deletions::delete_organization(&pool, cache, &announce, &id, &stopped)
                .await?
            {
                Ok(done) => deleted = done,
                Err(crate::deletions::StillCharged) => continue,
            }
            tracing::warn!(org_id = %id, ?deleted, "Organization hard deleted by admin");
        } else {
            // Soft delete - mark the plan "deleted" AND revoke the org's API keys, so a
            // soft-deleted org can no longer authenticate. Marking plan_tier alone left
            // every existing key fully usable (auth only checks api_keys.is_active).
            //
            // Everything that acts for the org without a key stops too: its cron
            // schedules (they kept enqueueing jobs nothing could claim), its outgoing
            // webhooks (they kept delivering to the customer's endpoint), and its
            // incoming-webhook token (an upstream holding it kept creating jobs).
            // All of it, or none of it, in one transaction.
            let mut tx = state.db.pool().begin().await?;
            if crate::deletions::still_charged(&mut tx, &id, &stopped).await? {
                continue;
            }
            let key_hashes = crate::deletions::retire_organization(&mut tx, &id).await?;
            tx.commit().await?;
            crate::deletions::evict_api_keys(state.cache.as_ref(), &key_hashes).await;
            deleted = Some(Deleted::Done);

            tracing::info!(
                org_id = %id,
                "Organization soft deleted by admin (API keys revoked, schedules and webhooks stopped)"
            );
        }
        break;
    }
    let Some(deleted) = deleted else {
        return Err(not_deleted(&state, &id).await?);
    };

    // Both branches: drop the cached plan limits so a deleted org cannot keep
    // spending its old bucket for the remainder of the 60s TTL.
    invalidate_org_rate_limits(state.cache.as_ref(), &id).await;

    Ok(deleted)
}

#[derive(Debug, Deserialize)]
pub struct DeleteOrgQuery {
    /// If true, permanently delete including all data
    pub hard_delete: Option<bool>,
}

// ============================================================================
// Platform Stats
// ============================================================================

/// Platform-wide statistics
#[derive(Debug, Serialize)]
pub struct PlatformStats {
    pub organizations: OrgStats,
    pub jobs: JobStats,
    pub workers: WorkerStats,
    pub system: SystemStats,
}

#[derive(Debug, Serialize)]
pub struct OrgStats {
    pub total: i64,
    pub by_plan: Vec<PlanCount>,
    pub created_today: i64,
    pub created_this_week: i64,
}

#[derive(Debug, Serialize)]
pub struct PlanCount {
    pub plan: String,
    pub count: i64,
}

#[derive(Debug, Serialize)]
pub struct JobStats {
    pub total_active: i64,
    pub pending: i64,
    pub processing: i64,
    pub completed_24h: i64,
    pub failed_24h: i64,
}

#[derive(Debug, Serialize)]
pub struct WorkerStats {
    pub total: i64,
    pub healthy: i64,
    pub degraded: i64,
}

#[derive(Debug, Serialize)]
pub struct SystemStats {
    pub api_version: String,
    pub uptime_seconds: u64,
}

/// Get platform-wide statistics
///
/// GET /api/v1/admin/stats
pub async fn get_platform_stats(State(state): State<AppState>) -> AppResult<Json<PlatformStats>> {
    // Organization stats
    let total_orgs: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM organizations")
        .fetch_one(state.db.pool())
        .await?;

    let orgs_by_plan: Vec<(String, i64)> = sqlx::query_as(
        "SELECT plan_tier, COUNT(*) FROM organizations GROUP BY plan_tier ORDER BY COUNT(*) DESC",
    )
    .fetch_all(state.db.pool())
    .await?;

    let orgs_today: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM organizations WHERE created_at > CURRENT_DATE")
            .fetch_one(state.db.pool())
            .await?;

    let orgs_week: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM organizations WHERE created_at > CURRENT_DATE - INTERVAL '7 days'",
    )
    .fetch_one(state.db.pool())
    .await?;

    // Job stats
    let job_counts: (i64, i64, i64, i64, i64) = sqlx::query_as(
        r#"
        SELECT
            COUNT(*) FILTER (WHERE status IN ('pending', 'processing', 'scheduled')),
            COUNT(*) FILTER (WHERE status = 'pending'),
            COUNT(*) FILTER (WHERE status = 'processing'),
            COUNT(*) FILTER (WHERE status = 'completed' AND completed_at > NOW() - INTERVAL '24 hours'),
            COUNT(*) FILTER (WHERE status IN ('failed', 'deadletter') AND updated_at > NOW() - INTERVAL '24 hours')
        FROM jobs
        "#
    )
    .fetch_one(state.db.pool())
    .await?;

    // Worker stats
    let worker_counts: (i64, i64, i64) = sqlx::query_as(
        r#"
        SELECT
            COUNT(*),
            COUNT(*) FILTER (WHERE status = 'healthy'),
            COUNT(*) FILTER (WHERE status = 'degraded')
        FROM workers
        WHERE last_heartbeat > NOW() - INTERVAL '1 minute'
        "#,
    )
    .fetch_one(state.db.pool())
    .await?;

    Ok(Json(PlatformStats {
        organizations: OrgStats {
            total: total_orgs.0,
            by_plan: orgs_by_plan
                .into_iter()
                .map(|(plan, count)| PlanCount { plan, count })
                .collect(),
            created_today: orgs_today.0,
            created_this_week: orgs_week.0,
        },
        jobs: JobStats {
            total_active: job_counts.0,
            pending: job_counts.1,
            processing: job_counts.2,
            completed_24h: job_counts.3,
            failed_24h: job_counts.4,
        },
        workers: WorkerStats {
            total: worker_counts.0,
            healthy: worker_counts.1,
            degraded: worker_counts.2,
        },
        system: SystemStats {
            api_version: "v1".to_string(),
            uptime_seconds: state.start_time.elapsed().as_secs(),
        },
    }))
}

// ============================================================================
// Plans
// ============================================================================

/// List all available plan tiers with their limits
///
/// GET /api/v1/admin/plans
pub async fn list_plans() -> Json<Vec<PlanLimits>> {
    Json(PlanLimits::all_tiers())
}

// ============================================================================
// Admin Organization Creation
// ============================================================================

/// Request to create an organization as admin (an unknown field is a 422)
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminCreateOrgRequest {
    /// Organization name
    pub name: String,
    /// URL-friendly slug
    pub slug: String,
    /// Optional billing email
    pub billing_email: Option<String>,
    /// Optional plan tier (defaults to DEFAULT_PLAN_TIER)
    pub plan_tier: Option<String>,
    /// Optional settings; the webhook token is always generated
    pub settings: Option<serde_json::Value>,
    /// Optional limit overrides (null or an empty object: plan defaults)
    pub custom_limits: Option<serde_json::Value>,
}

/// Response for admin organization creation
#[derive(Debug, Serialize)]
pub struct AdminCreateOrgResponse {
    /// The created organization
    pub organization: Organization,
    /// Initial API key (only shown once!)
    pub api_key: AdminApiKeyResponse,
}

/// API key info in admin response
#[derive(Debug, Serialize)]
pub struct AdminApiKeyResponse {
    pub id: String,
    /// The raw API key - SAVE THIS, it's only shown once!
    pub key: String,
    pub name: String,
    pub created_at: chrono::DateTime<Utc>,
    /// When the key stops working (null: never)
    pub expires_at: Option<DateTime<Utc>>,
    /// The key's own cap in requests per minute (null: the plan's limit only)
    pub rate_limit: Option<i32>,
}

/// An operator vouches for the address, and email login resolves the account by
/// it, so it has to be an address.
fn check_billing_email(email: &str) -> AppResult<()> {
    use validator::ValidateEmail;
    if email.trim().validate_email() {
        Ok(())
    } else {
        Err(AppError::Validation("Invalid email format".to_string()))
    }
}

fn login_email_conflict(error: sqlx::Error) -> AppError {
    if crate::api::handlers::organizations::is_login_email_conflict(&error) {
        AppError::Conflict(
            "Another organization already uses this billing email; email login resolves \
             an account by it, so it must be unique"
                .to_string(),
        )
    } else {
        AppError::Database(error)
    }
}

/// Create a new organization (admin-only)
///
/// POST /api/v1/admin/organizations
///
/// Unlike the public registration endpoint, admin can:
/// - Create organizations regardless of registration mode
/// - Set the initial plan tier
pub async fn create_organization(
    State(state): State<AppState>,
    Json(request): Json<AdminCreateOrgRequest>,
) -> AppResult<(StatusCode, Json<AdminCreateOrgResponse>)> {
    use uuid::Uuid;

    // Validate name
    if request.name.len() < 3 || request.name.len() > 100 {
        return Err(AppError::Validation(
            "Name must be 3-100 characters".to_string(),
        ));
    }

    // Validate slug
    if request.slug.len() < 3 || request.slug.len() > 50 {
        return Err(AppError::Validation(
            "Slug must be 3-50 characters".to_string(),
        ));
    }
    if !request
        .slug
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(AppError::Validation(
            "Slug can only contain lowercase letters, digits, and hyphens".to_string(),
        ));
    }
    if request.slug.starts_with('-') || request.slug.ends_with('-') {
        return Err(AppError::Validation(
            "Slug cannot start or end with a hyphen".to_string(),
        ));
    }

    if let Some(ref settings) = request.settings {
        if !settings.is_object() {
            return Err(AppError::Validation(
                "settings must be a JSON object".to_string(),
            ));
        }
        crate::api::handlers::organizations::check_settings_size(settings)?;
    }
    let custom_limits = request
        .custom_limits
        .filter(|limits| !limits.is_null() && *limits != serde_json::json!({}));
    if let Some(ref limits) = custom_limits {
        crate::config::plans::validate_custom_limits(limits).map_err(AppError::Validation)?;
    }

    if let Some(ref email) = request.billing_email {
        check_billing_email(email)?;
        if crate::api::handlers::organizations::billing_email_taken(state.db.pool(), email, None)
            .await?
        {
            return Err(AppError::Conflict(
                "Another organization already uses this billing email; email login resolves \
                 an account by it, so it must be unique"
                    .to_string(),
            ));
        }
    }

    let plan_tier = match &request.plan_tier {
        Some(tier) => {
            let valid_plans = crate::config::PLAN_TIERS;
            if !valid_plans.contains(&tier.to_lowercase().as_str()) {
                return Err(AppError::Validation(format!(
                    "Invalid plan tier: {}. Valid options: {:?}",
                    tier, valid_plans
                )));
            }
            tier.to_lowercase()
        }
        // An explicit plan wins; otherwise the install's DEFAULT_PLAN_TIER.
        None => state.settings.registration.default_plan_tier.clone(),
    };

    let org_id = Uuid::new_v4().to_string();
    let now = Utc::now();

    // Generate a secure webhook token for incoming webhooks
    let webhook_token = generate_webhook_token();
    let initial_settings = crate::api::handlers::organizations::settings_with_webhook_token(
        request.settings.unwrap_or_default(),
        &webhook_token,
    );

    // The initial API key, hashed before the transaction: that can take seconds,
    // and must not hold a database connection meanwhile.
    // Uses sp_ prefix (new standard); sk_ is legacy and only accepted for backward compatibility
    let api_key_id = Uuid::new_v4().to_string();
    let raw_key = format!(
        "sp_{}_{}",
        if state.settings.server.environment == crate::config::Environment::Production {
            "live"
        } else {
            "test"
        },
        generate_secure_key()
    );
    let key_prefix: String = raw_key.chars().take(8).collect();
    let key_hash = crate::api::middleware::bcrypt_gate::hash(&raw_key).await?;
    let lookup_hash = crate::models::api_key_lookup_hash(&raw_key);

    // Create the organization and its initial API key in ONE transaction: a failure
    // inserting the API key previously left an orphan organization holding the (now
    // taken) slug, which the caller could neither use nor recreate.
    let mut tx = state.db.pool().begin().await?;

    // Create organization with specified plan tier
    let org = sqlx::query_as::<_, Organization>(
        concat!(r#"
        INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at, settings, custom_limits, created_at, updated_at)
        -- An operator creating the org vouches for the address (see update_organization).
        VALUES ($1, $2, $3, $4, $5, CASE WHEN $5::TEXT IS NULL THEN NULL ELSE $7 END, $6, $8, $7, $7)
        RETURNING "#, columns!(organizations)),
    )
    .bind(&org_id)
    .bind(&request.name)
    .bind(&request.slug)
    .bind(&plan_tier)
    .bind(
        request
            .billing_email
            .as_deref()
            .map(crate::api::handlers::organizations::normalize_billing_email),
    )
    .bind(&initial_settings)
    .bind(now)
    .bind(&custom_limits)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match login_email_conflict(e) {
        AppError::Database(e) if e.to_string().contains("duplicate key") => {
            AppError::Conflict("Organization with this slug already exists".to_string())
        }
        other => other,
    })?;

    let key_name = "Initial Admin Key".to_string();
    let queues: Vec<String> = vec!["*".to_string()];

    sqlx::query(
        r#"
        INSERT INTO api_keys (
            id, organization_id, key_hash, key_prefix, name, queues, rate_limit,
            is_active, created_at, expires_at, lookup_hash
        )
        VALUES ($1, $2, $3, $4, $5, $6, NULL, TRUE, $7, NULL, $8)
        "#,
    )
    .bind(&api_key_id)
    .bind(&org_id)
    .bind(&key_hash)
    .bind(&key_prefix)
    .bind(&key_name)
    .bind(&queues)
    .bind(now)
    .bind(&lookup_hash)
    .execute(&mut *tx)
    .await?;

    if request.plan_tier.is_some() {
        remember_operator_plan(&mut tx, &org, &plan_tier, None).await?;
    }
    tx.commit().await?;

    tracing::info!(
        org_id = %org_id,
        org_name = %request.name,
        plan_tier = %plan_tier,
        "Admin created organization"
    );

    Ok((
        StatusCode::CREATED,
        Json(AdminCreateOrgResponse {
            organization: org,
            api_key: AdminApiKeyResponse {
                id: api_key_id,
                key: raw_key,
                name: key_name,
                created_at: now,
                expires_at: None,
                rate_limit: None,
            },
        }),
    ))
}

// ============================================================================
// Admin API Key Management
// ============================================================================

/// Request to create an API key for an organization (an unknown field is a 422)
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminCreateApiKeyRequest {
    /// Key name
    pub name: String,
    /// Queue access patterns (["*"] for all)
    pub queues: Option<Vec<String>>,
    /// Per-key cap in requests per minute (1-10000); can only lower the plan's limit
    pub rate_limit: Option<i32>,
    /// When the key stops working (must be in the future)
    pub expires_at: Option<DateTime<Utc>>,
}

/// Create an API key for an organization (admin-only)
///
/// POST /api/v1/admin/organizations/{id}/api-keys
pub async fn create_api_key(
    State(state): State<AppState>,
    Path(org_id): Path<String>,
    Json(request): Json<AdminCreateApiKeyRequest>,
) -> AppResult<(StatusCode, Json<AdminApiKeyResponse>)> {
    use uuid::Uuid;

    // Verify organization exists
    let org: Option<Organization> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(organizations),
        " FROM organizations WHERE id = $1"
    ))
    .bind(&org_id)
    .fetch_optional(state.db.pool())
    .await?;

    let org = org.ok_or_else(|| AppError::NotFound("Organization not found".to_string()))?;

    if org.plan_tier == "deleted" {
        return Err(AppError::BadRequest(
            "Cannot create API keys for a deleted organization".to_string(),
        ));
    }

    // Validate name
    if request.name.is_empty() || request.name.len() > 100 {
        return Err(AppError::Validation(
            "Key name must be 1-100 characters".to_string(),
        ));
    }

    // The same rules as POST /api-keys: a queue entry that is not `*`, a name or
    // a trailing `prefix.*` pattern was stored as given and matched no queue.
    if let Some(queues) = &request.queues {
        crate::models::validate_queues(queues).map_err(|e| {
            AppError::Validation(
                e.message
                    .map(|m| m.into_owned())
                    .unwrap_or_else(|| "Invalid queues".to_string()),
            )
        })?;
    }

    crate::models::check_key_limits(request.rate_limit, request.expires_at).map_err(|e| {
        AppError::Validation(
            e.message
                .map(|m| m.into_owned())
                .unwrap_or_else(|| "Invalid key limits".to_string()),
        )
    })?;

    let now = Utc::now();
    // Uses sp_ prefix (new standard); sk_ is legacy and only accepted for backward compatibility
    let api_key_id = Uuid::new_v4().to_string();
    let raw_key = format!(
        "sp_{}_{}",
        if state.settings.server.environment == crate::config::Environment::Production {
            "live"
        } else {
            "test"
        },
        generate_secure_key()
    );
    let key_prefix: String = raw_key.chars().take(8).collect();
    let key_hash = crate::api::middleware::bcrypt_gate::hash(&raw_key).await?;
    let lookup_hash = crate::models::api_key_lookup_hash(&raw_key);

    let queues = request.queues.unwrap_or_else(|| vec!["*".to_string()]);

    sqlx::query(
        r#"
        INSERT INTO api_keys (
            id, organization_id, key_hash, key_prefix, name, queues, rate_limit,
            is_active, created_at, expires_at, lookup_hash
        )
        VALUES ($1, $2, $3, $4, $5, $6, $9, TRUE, $7, $10, $8)
        "#,
    )
    .bind(&api_key_id)
    .bind(&org_id)
    .bind(&key_hash)
    .bind(&key_prefix)
    .bind(&request.name)
    .bind(&queues)
    .bind(now)
    .bind(&lookup_hash)
    .bind(request.rate_limit)
    .bind(request.expires_at)
    .execute(state.db.pool())
    .await?;

    tracing::info!(
        org_id = %org_id,
        org_name = %org.name,
        key_id = %api_key_id,
        key_name = %request.name,
        "Admin created API key for organization"
    );

    Ok((
        StatusCode::CREATED,
        Json(AdminApiKeyResponse {
            id: api_key_id,
            key: raw_key,
            name: request.name,
            created_at: now,
            expires_at: request.expires_at,
            rate_limit: request.rate_limit,
        }),
    ))
}

// ============================================================================
// Admin Usage Management
// ============================================================================

/// Reset organization usage counters
///
/// POST /api/v1/admin/organizations/{id}/reset-usage
///
/// Resets daily job counter to 0. Useful for support scenarios.
pub async fn reset_usage(
    State(state): State<AppState>,
    Path(org_id): Path<String>,
) -> AppResult<StatusCode> {
    // Verify organization exists
    let org: Option<Organization> = sqlx::query_as(concat!(
        "SELECT ",
        columns!(organizations),
        " FROM organizations WHERE id = $1"
    ))
    .bind(&org_id)
    .fetch_optional(state.db.pool())
    .await?;

    let org = org.ok_or_else(|| AppError::NotFound("Organization not found".to_string()))?;

    // Reset usage counters - reset daily counter and last_daily_reset to today
    // so the counter effectively becomes 0 for today
    sqlx::query(
        r#"
        UPDATE organization_usage
        SET jobs_created_today = 0,
            last_daily_reset = CURRENT_DATE,
            updated_at = CURRENT_TIMESTAMP
        WHERE organization_id = $1
        "#,
    )
    .bind(&org_id)
    .execute(state.db.pool())
    .await?;

    tracing::info!(
        org_id = %org_id,
        org_name = %org.name,
        "Admin reset usage counters for organization"
    );

    Ok(StatusCode::NO_CONTENT)
}

/// Generate a secure random API key
fn generate_secure_key() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes);
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
}

/// Generate a secure webhook token for incoming webhooks
fn generate_webhook_token() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let mut bytes = [0u8; 24]; // 24 bytes = 32 base64 chars
    rng.fill(&mut bytes);
    format!(
        "whk_{}",
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_settings_replace_keeps_webhook_token() {
        let existing = serde_json::json!({"webhook_token": "whk_keep", "description": "old"});
        let incoming = serde_json::json!({"description": "new"});
        let got = crate::api::handlers::organizations::preserve_webhook_token(&existing, incoming)
            .unwrap();
        assert_eq!(got["webhook_token"], "whk_keep");
        assert_eq!(got["description"], "new");
    }

    #[test]
    fn test_update_org_request_distinguishes_absent_null_and_value() {
        // Absent → None (keep current).
        let r: UpdateOrgRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(r.custom_limits, None);
        assert_eq!(r.stripe_customer_id, None);
        assert_eq!(r.stripe_subscription_id, None);

        // Explicit null → Some(None) (clear / reset to defaults). This is the case a
        // plain Option<Option<T>> silently collapsed to None, so null was ignored.
        let r: UpdateOrgRequest =
            serde_json::from_str(r#"{"custom_limits":null,"stripe_customer_id":null}"#).unwrap();
        assert_eq!(r.custom_limits, Some(None));
        assert_eq!(r.stripe_customer_id, Some(None));

        // Present value → Some(Some(v)) (override / set).
        let r: UpdateOrgRequest = serde_json::from_str(
            r#"{"custom_limits":{"max_jobs_per_day":5},"stripe_customer_id":"cus_1"}"#,
        )
        .unwrap();
        assert_eq!(
            r.custom_limits,
            Some(Some(serde_json::json!({"max_jobs_per_day": 5})))
        );
        assert_eq!(r.stripe_customer_id, Some(Some("cus_1".to_string())));
    }

    #[test]
    fn test_admin_usage_stats_from_resource_counts() {
        let counts = ResourceCounts {
            jobs_today: 100,
            active_jobs: 25,
            queues: 5,
            workers: 10,
            api_keys: 3,
            schedules: 2,
            workflows: 1,
            webhooks: 4,
        };

        let stats: AdminUsageStats = counts.into();
        assert_eq!(stats.jobs_today, 100);
        assert_eq!(stats.active_jobs, 25);
        assert_eq!(stats.queues, 5);
        assert_eq!(stats.workers, 10);
        assert_eq!(stats.api_keys, 3);
    }

    #[test]
    fn test_admin_organization_serialization() {
        let org = AdminOrganization {
            id: "org-123".to_string(),
            name: "Test Organization".to_string(),
            slug: "test-org".to_string(),
            plan_tier: "starter".to_string(),
            billing_email: Some("billing@test.com".to_string()),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            usage: AdminUsageStats {
                jobs_today: 50,
                active_jobs: 10,
                queues: 3,
                workers: 5,
                api_keys: 2,
            },
        };

        let json = serde_json::to_string(&org).unwrap();
        assert!(json.contains("org-123"));
        assert!(json.contains("Test Organization"));
        assert!(json.contains("starter"));
        assert!(json.contains("billing@test.com"));
    }

    #[test]
    fn test_admin_organization_without_billing_email() {
        let org = AdminOrganization {
            id: "org-456".to_string(),
            name: "No Email Org".to_string(),
            slug: "no-email".to_string(),
            plan_tier: "free".to_string(),
            billing_email: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            usage: AdminUsageStats {
                jobs_today: 0,
                active_jobs: 0,
                queues: 0,
                workers: 0,
                api_keys: 1,
            },
        };

        let json = serde_json::to_string(&org).unwrap();
        assert!(json.contains("no-email"));
        assert!(json.contains("free"));
    }

    #[test]
    fn test_list_orgs_query_defaults() {
        let query: ListOrgsQuery = serde_json::from_str("{}").unwrap();
        assert!(query.plan_tier.is_none());
        assert!(query.search.is_none());
        assert!(query.limit.is_none());
        assert!(query.offset.is_none());
        assert!(query.sort_by.is_none());
        assert!(query.sort_order.is_none());
    }

    #[test]
    fn test_list_orgs_query_with_values() {
        let json = r#"{
            "plan_tier": "pro",
            "search": "test",
            "limit": 25,
            "offset": 50,
            "sort_by": "name",
            "sort_order": "asc"
        }"#;
        let query: ListOrgsQuery = serde_json::from_str(json).unwrap();
        assert_eq!(query.plan_tier, Some("pro".to_string()));
        assert_eq!(query.search, Some("test".to_string()));
        assert_eq!(query.limit, Some(25));
        assert_eq!(query.offset, Some(50));
        assert_eq!(query.sort_by, Some("name".to_string()));
        assert_eq!(query.sort_order, Some("asc".to_string()));
    }

    #[test]
    fn test_list_orgs_response_serialization() {
        let response = ListOrgsResponse {
            organizations: vec![],
            total: 0,
            limit: 50,
            offset: 0,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"total\":0"));
        assert!(json.contains("\"limit\":50"));
        assert!(json.contains("\"offset\":0"));
    }

    #[test]
    fn test_generate_secure_key_length() {
        let key = generate_secure_key();
        // 32 bytes base64 encoded (URL safe, no padding) = 43 characters
        assert_eq!(key.len(), 43);
    }

    #[test]
    fn test_generate_secure_key_uniqueness() {
        let key1 = generate_secure_key();
        let key2 = generate_secure_key();
        assert_ne!(key1, key2);
    }

    #[test]
    fn test_generate_secure_key_characters() {
        let key = generate_secure_key();
        // URL-safe base64 only contains alphanumeric, -, and _
        assert!(key
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn test_admin_create_org_request_deserialization() {
        let json = r#"{
            "name": "New Org",
            "slug": "new-org",
            "billing_email": "billing@neworg.com",
            "plan_tier": "starter"
        }"#;
        let request: AdminCreateOrgRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.name, "New Org");
        assert_eq!(request.slug, "new-org");
        assert_eq!(
            request.billing_email,
            Some("billing@neworg.com".to_string())
        );
        assert_eq!(request.plan_tier, Some("starter".to_string()));
    }

    #[test]
    fn test_admin_create_org_request_defaults() {
        let json = r#"{
            "name": "Minimal Org",
            "slug": "minimal-org"
        }"#;
        let request: AdminCreateOrgRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.plan_tier, None);
        assert_eq!(request.billing_email, None);
    }

    #[test]
    fn test_admin_create_api_key_request_deserialization() {
        let json = r#"{
            "name": "Test Key",
            "queues": ["default", "emails"]
        }"#;
        let request: AdminCreateApiKeyRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.name, "Test Key");
        assert_eq!(
            request.queues,
            Some(vec!["default".to_string(), "emails".to_string()])
        );
    }

    #[test]
    fn test_admin_api_key_response_serialization() {
        let response = AdminApiKeyResponse {
            id: "key-123".to_string(),
            name: "My API Key".to_string(),
            key: "sp_test_abc123xyz".to_string(),
            created_at: Utc::now(),
            expires_at: None,
            rate_limit: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("key-123"));
        assert!(json.contains("sp_test_abc123xyz"));
        assert!(json.contains("My API Key"));
    }
}
