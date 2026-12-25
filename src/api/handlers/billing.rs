//! Billing handlers for Stripe integration
//!
//! This module provides endpoints for:
//! - Getting billing status
//! - Creating Checkout and billing portal sessions
//! - Handling Stripe billing webhooks

use std::sync::OnceLock;
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{Extension, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tracing::{error, info, warn};

use crate::api::handlers::require_unrestricted_key;
use crate::api::middleware::plan_rate_limit::invalidate_org_rate_limits;
use crate::api::AppState;
use crate::config::{Environment, StripeSettings};
use crate::error::{AppError, AppResult, ErrorResponse};
use crate::models::ApiKeyContext;

type HmacSha256 = Hmac<Sha256>;

/// Organization billing data tuple from database query
type OrgBillingData = (
    String,                // plan_tier
    Option<String>,        // stripe_customer_id
    Option<String>,        // stripe_subscription_id
    Option<String>,        // stripe_subscription_status
    Option<DateTime<Utc>>, // stripe_current_period_end
    Option<bool>,          // stripe_cancel_at_period_end
);

/// Maximum age for Stripe webhook timestamps (5 minutes)
const STRIPE_TIMESTAMP_TOLERANCE_SECS: i64 = 300;

/// How long a `processing` claim on a Stripe event is respected before a retry
/// may take it over.
///
/// Must comfortably exceed the slowest handler. `handle_checkout_completed`
/// makes outbound Stripe API calls (see `cancel_stripe_subscription`), so this
/// is sized for a slow round trip plus retries rather than for local DB work.
/// Too low and a genuinely in-flight event gets processed twice concurrently;
/// too high and a crashed attempt stays stuck for that long. The handlers are
/// idempotent, so erring high costs only latency-to-recovery.
const STRIPE_CLAIM_STALE_AFTER_SECS: i64 = 300;

/// Upper bound for one Stripe API call.
///
/// A webhook makes up to a few calls in a row (reconcile, then cancel a
/// superseded subscription) and the router's 30 s request timeout drops the
/// whole handler, so a hung call has to give up well before that.
const STRIPE_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

const STRIPE_API_BASE: &str = "https://api.stripe.com";

tokio::task_local! {
    /// Stripe API base URL for the current task, set only by tests.
    static STRIPE_API_BASE_OVERRIDE: String;
}

/// Run `fut` with every Stripe API call it makes sent to `base` instead of
/// api.stripe.com. Integration tests use it to point the handlers at a mock
/// Stripe server; nothing in the service calls it.
#[doc(hidden)]
pub async fn with_stripe_api_base<F: std::future::Future>(base: String, fut: F) -> F::Output {
    STRIPE_API_BASE_OVERRIDE.scope(base, fut).await
}

fn stripe_api_url(path: &str) -> String {
    let base = STRIPE_API_BASE_OVERRIDE
        .try_with(|base| base.trim_end_matches('/').to_string())
        .unwrap_or_else(|_| STRIPE_API_BASE.to_string());
    format!("{base}{path}")
}

/// Shared Stripe HTTP client with a request timeout.
fn stripe_http_client() -> AppResult<reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(STRIPE_HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| AppError::Internal(format!("Failed to build HTTP client: {}", e)))?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

/// Checkout Session metadata key naming the organization a checkout is for.
///
/// `POST /billing/checkout` sets it, with the Stripe secret key, for the
/// authenticated organization. On a Payment Link the operator can set it in Stripe,
/// which copies it to the sessions of the link. The address of a link can carry a
/// `client_reference_id` but no metadata, so this key is what makes a completed
/// checkout trustworthy.
const CHECKOUT_ORG_METADATA_KEY: &str = "spooled_org_id";

/// Where Checkout sends the customer back to when `FRONTEND_URL` is not set.
const DEFAULT_FRONTEND_URL: &str = "https://spooled.cloud";

/// Billing status response
#[derive(Debug, Serialize)]
pub struct BillingStatusResponse {
    /// Current plan tier
    pub plan_tier: String,
    /// Stripe subscription ID (if any)
    pub stripe_subscription_id: Option<String>,
    /// Subscription status (active, past_due, canceled, etc.)
    pub stripe_subscription_status: Option<String>,
    /// Current billing period end
    pub stripe_current_period_end: Option<DateTime<Utc>>,
    /// Whether subscription will cancel at period end
    pub stripe_cancel_at_period_end: Option<bool>,
    /// Whether user has a Stripe customer
    pub has_stripe_customer: bool,
}

/// Get billing status
///
/// GET /api/v1/billing/status
pub async fn status(
    State(state): State<AppState>,
    Extension(context): Extension<ApiKeyContext>,
) -> AppResult<Json<BillingStatusResponse>> {
    // Subscription id and period end are account data, not queue data: a
    // queue-scoped worker key has no business reading them (same as the portal).
    require_unrestricted_key(&context, "read billing status")?;

    // Fetch organization billing data
    let org: Option<OrgBillingData> = sqlx::query_as(
        r#"
        SELECT 
            plan_tier,
            stripe_customer_id,
            stripe_subscription_id,
            stripe_subscription_status,
            stripe_current_period_end,
            stripe_cancel_at_period_end
        FROM organizations 
        WHERE id = $1
        "#,
    )
    .bind(&context.organization_id)
    .fetch_optional(state.db.pool())
    .await?;

    let Some((
        plan_tier,
        stripe_customer_id,
        stripe_subscription_id,
        stripe_subscription_status,
        stripe_current_period_end,
        stripe_cancel_at_period_end,
    )) = org
    else {
        return Err(AppError::NotFound("Organization not found".to_string()));
    };

    Ok(Json(BillingStatusResponse {
        plan_tier,
        stripe_subscription_id,
        stripe_subscription_status,
        stripe_current_period_end,
        stripe_cancel_at_period_end,
        has_stripe_customer: stripe_customer_id.is_some(),
    }))
}

/// Create billing portal session request
#[derive(Debug, Deserialize)]
pub struct CreatePortalRequest {
    /// Return URL after exiting the portal
    pub return_url: String,
}

/// Create billing portal session response
#[derive(Debug, Serialize)]
pub struct CreatePortalResponse {
    /// URL to redirect the user to
    pub url: String,
}

/// Create a Stripe billing portal session
///
/// POST /api/v1/billing/portal
pub async fn create_portal(
    State(state): State<AppState>,
    Extension(context): Extension<ApiKeyContext>,
    Json(request): Json<CreatePortalRequest>,
) -> Result<Json<CreatePortalResponse>, CheckoutError> {
    require_unrestricted_key(&context, "open the billing portal")?;

    let Some(stripe_secret) = state.stripe.secret_key.as_deref() else {
        return Err(CheckoutError::Unavailable(
            "Billing is not configured".to_string(),
        ));
    };

    // Reject open redirects: Stripe sends the user to return_url after the
    // portal. Without an origin allowlist any API-key holder can mint a portal
    // session that lands the victim on an attacker-controlled page.
    validate_portal_return_url(
        &request.return_url,
        &state.settings.server.cors_allowed_origins,
        state.settings.server.environment,
    )?;

    // Get customer ID
    let customer_id: Option<(Option<String>,)> =
        sqlx::query_as("SELECT stripe_customer_id FROM organizations WHERE id = $1")
            .bind(&context.organization_id)
            .fetch_optional(state.db.pool())
            .await?;

    let Some((Some(customer_id),)) = customer_id else {
        return Err(AppError::BadRequest(
            "No billing account found. Please subscribe to a plan first.".to_string(),
        )
        .into());
    };

    // Create billing portal session via Stripe API
    let client = stripe_http_client()?;

    let mut form_params = vec![
        ("customer", customer_id.as_str()),
        ("return_url", request.return_url.as_str()),
    ];

    // Add configuration if specified
    if let Some(config_id) = state
        .stripe
        .billing_portal_config_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        form_params.push(("configuration", config_id));
    }

    let unavailable = || {
        CheckoutError::Unavailable(
            "The billing portal is temporarily unavailable; try again".to_string(),
        )
    };
    let response = client
        .post(stripe_api_url("/v1/billing_portal/sessions"))
        .header("Authorization", format!("Bearer {}", stripe_secret))
        .form(&form_params)
        .send()
        .await
        .map_err(|e| {
            error!(error = %e.without_url(), "Failed to create a Stripe portal session");
            unavailable()
        })?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        error!(error = %error_text, "Stripe portal session creation failed");
        return Err(unavailable());
    }

    let portal: StripePortalSession = response.json().await.map_err(|e| {
        error!(error = %e.without_url(), "Stripe's portal session could not be read");
        unavailable()
    })?;

    info!(
        org_id = %context.organization_id,
        "Created billing portal session"
    );

    Ok(Json(CreatePortalResponse { url: portal.url }))
}

#[derive(Debug, Deserialize)]
struct StripePortalSession {
    url: String,
}

/// Create checkout session request
#[derive(Debug, Deserialize)]
pub struct CreateCheckoutRequest {
    /// Plan to buy: "starter" or "pro"
    pub plan: Option<String>,
}

/// Create checkout session response
#[derive(Debug, Serialize)]
pub struct CreateCheckoutResponse {
    /// Stripe-hosted Checkout page to redirect the user to
    pub url: String,
    /// Checkout Session id (cs_...)
    pub session_id: String,
}

#[derive(Debug, Deserialize)]
struct StripeCheckoutSession {
    id: String,
    url: Option<String>,
}

/// Errors of `POST /billing/checkout` and `/portal`: the usual API errors, plus 503 for
/// "billing is not available", which `AppError` has no variant for.
#[derive(Debug)]
pub enum CheckoutError {
    App(AppError),
    Unavailable(String),
}

impl From<AppError> for CheckoutError {
    fn from(e: AppError) -> Self {
        Self::App(e)
    }
}

impl From<sqlx::Error> for CheckoutError {
    fn from(e: sqlx::Error) -> Self {
        Self::App(e.into())
    }
}

impl IntoResponse for CheckoutError {
    fn into_response(self) -> Response {
        match self {
            Self::App(e) => e.into_response(),
            Self::Unavailable(message) => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    code: "SERVICE_UNAVAILABLE".to_string(),
                    message,
                    details: None,
                }),
            )
                .into_response(),
        }
    }
}

/// Organization fields the checkout endpoint needs.
#[derive(sqlx::FromRow)]
struct CheckoutOrg {
    plan_tier: String,
    stripe_customer_id: Option<String>,
    stripe_subscription_id: Option<String>,
    stripe_subscription_status: Option<String>,
    billing_email: Option<String>,
    billing_email_verified_at: Option<DateTime<Utc>>,
    plan_set_by_operator: bool,
}

/// The plan named in a checkout request body: "starter" or "pro".
fn parse_checkout_plan(body: &[u8]) -> AppResult<&'static str> {
    let invalid = || AppError::Validation("plan must be \"starter\" or \"pro\"".to_string());
    let request: CreateCheckoutRequest = serde_json::from_slice(body).map_err(|_| invalid())?;
    match request.plan.as_deref().map(str::trim) {
        Some("starter") => Ok("starter"),
        Some("pro") => Ok("pro"),
        _ => Err(invalid()),
    }
}

fn checkout_price_id<'a>(stripe: &'a StripeSettings, plan: &str) -> Option<&'a str> {
    let price = match plan {
        "starter" => stripe.starter_price_id.as_deref(),
        "pro" => stripe.pro_price_id.as_deref(),
        _ => None,
    };
    price.map(str::trim).filter(|p| !p.is_empty())
}

/// Base URL of the website Checkout returns the customer to.
fn checkout_return_base() -> String {
    std::env::var("FRONTEND_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_FRONTEND_URL.to_string())
}

/// Form body of the Stripe `POST /v1/checkout/sessions` call.
///
/// The organization goes into `client_reference_id` (for the Stripe dashboard)
/// and into session and subscription metadata, which the webhook trusts. An
/// existing Stripe customer is reused so the new subscription stays reachable
/// from the same billing portal; otherwise Checkout is prefilled with the
/// verified billing email.
fn checkout_session_form(
    org_id: &str,
    price_id: &str,
    customer_id: Option<&str>,
    verified_email: Option<&str>,
    return_base: &str,
) -> Vec<(String, String)> {
    let mut form = vec![
        ("mode".to_string(), "subscription".to_string()),
        ("line_items[0][price]".to_string(), price_id.to_string()),
        ("line_items[0][quantity]".to_string(), "1".to_string()),
        ("client_reference_id".to_string(), org_id.to_string()),
        (
            format!("metadata[{CHECKOUT_ORG_METADATA_KEY}]"),
            org_id.to_string(),
        ),
        (
            format!("subscription_data[metadata][{CHECKOUT_ORG_METADATA_KEY}]"),
            org_id.to_string(),
        ),
        (
            "success_url".to_string(),
            format!("{return_base}/account/billing?checkout=success"),
        ),
        (
            "cancel_url".to_string(),
            format!("{return_base}/account/billing?checkout=cancel"),
        ),
    ];
    if let Some(customer_id) = customer_id {
        form.push(("customer".to_string(), customer_id.to_string()));
    } else if let Some(email) = verified_email {
        form.push(("customer_email".to_string(), email.to_string()));
    }
    form
}

/// Create a Stripe Checkout Session for the caller's organization
///
/// POST /api/v1/billing/checkout
///
/// Replaces the public Payment Links, whose `client_reference_id` is a URL
/// parameter anyone can edit: the session created here is bound to the
/// authenticated organization through metadata only this server can set.
pub async fn create_checkout(
    State(state): State<AppState>,
    Extension(context): Extension<ApiKeyContext>,
    body: Bytes,
) -> Result<Json<CreateCheckoutResponse>, CheckoutError> {
    require_unrestricted_key(&context, "start a checkout")?;

    let plan = parse_checkout_plan(&body)?;

    let Some(stripe_secret) = state.stripe.secret_key.as_deref() else {
        return Err(CheckoutError::Unavailable(
            "Billing is not configured".to_string(),
        ));
    };
    let Some(price_id) = checkout_price_id(&state.stripe, plan) else {
        return Err(CheckoutError::Unavailable(format!(
            "The {plan} plan is not available for purchase right now"
        )));
    };

    let org_id = context.organization_id.as_str();
    let org: Option<CheckoutOrg> = sqlx::query_as(
        r#"
        SELECT plan_tier, stripe_customer_id, stripe_subscription_id,
               stripe_subscription_status, billing_email, billing_email_verified_at,
               EXISTS (SELECT 1 FROM operator_plans WHERE organization_id = organizations.id)
                   AS plan_set_by_operator
        FROM organizations
        WHERE id = $1 AND plan_tier <> 'deleted'
        "#,
    )
    .bind(org_id)
    .fetch_optional(state.db.pool())
    .await?;
    let Some(org) = org else {
        return Err(AppError::NotFound("Organization not found".to_string()).into());
    };

    // Stripe does not manage a paid tier an operator set: there is no
    // subscription, or one for another plan. Starting checkout would charge for
    // a plan the org already has. Support has to change that tier.
    let paid_tier = matches!(
        org.plan_tier.to_ascii_lowercase().as_str(),
        "starter" | "pro" | "enterprise"
    );
    let has_subscription = org
        .stripe_subscription_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty());
    if paid_tier && !has_subscription {
        return Err(AppError::Conflict(
            "This organization is on a paid plan set by an operator and has no Stripe \
             subscription. Contact support to change plans."
                .to_string(),
        )
        .into());
    }
    if paid_tier && org.plan_set_by_operator {
        return Err(AppError::Conflict(
            "This organization is on a paid plan set by an operator. Contact support to \
             change plans."
                .to_string(),
        )
        .into());
    }

    let live = matches!(
        org.stripe_subscription_status.as_deref(),
        Some("active" | "trialing")
    );
    if org.plan_tier == plan && org.stripe_subscription_id.is_some() && live {
        return Err(AppError::Conflict(format!(
            "This organization already has an active {plan} subscription. \
             Use the billing portal to manage it."
        ))
        .into());
    }

    let verified_email = org
        .billing_email
        .as_deref()
        .filter(|_| org.billing_email_verified_at.is_some());
    let form = checkout_session_form(
        org_id,
        price_id,
        org.stripe_customer_id.as_deref(),
        verified_email,
        &checkout_return_base(),
    );

    let unavailable =
        || CheckoutError::Unavailable("Checkout is temporarily unavailable; try again".to_string());
    let response = stripe_http_client()?
        .post(stripe_api_url("/v1/checkout/sessions"))
        .header("Authorization", format!("Bearer {}", stripe_secret))
        .form(&form)
        .send()
        .await
        .map_err(|e| {
            error!(org_id = %org_id, error = %e, "Stripe checkout session request failed");
            unavailable()
        })?;

    if !response.status().is_success() {
        let status = response.status();
        let error_text = response.text().await.unwrap_or_default();
        error!(org_id = %org_id, status = %status, error = %error_text, "Stripe checkout session creation failed");
        return Err(unavailable());
    }

    let session: StripeCheckoutSession = response.json().await.map_err(|e| {
        error!(org_id = %org_id, error = %e, "Failed to parse Stripe checkout session");
        unavailable()
    })?;
    let Some(url) = session.url else {
        error!(org_id = %org_id, session_id = %session.id, "Stripe checkout session has no url");
        return Err(unavailable());
    };

    // Only the newest page can be paid: two paid pages are two subscriptions, one
    // of which would be cancelled without a refund.
    expire_open_checkouts(&state, org_id, Some(&session.id)).await?;

    // Written down before the customer gets the link: a session that is paid
    // after its organization was deleted is recognized by this row.
    sqlx::query(
        "INSERT INTO stripe_checkout_sessions (session_id, organization_id) VALUES ($1, $2) \
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(&session.id)
    .bind(org_id)
    .execute(state.db.pool())
    .await?;

    info!(org_id = %org_id, session_id = %session.id, plan = %plan, "Created Stripe checkout session");

    Ok(Json(CreateCheckoutResponse {
        url,
        session_id: session.id,
    }))
}

/// Handle Stripe billing webhook
///
/// POST /api/v1/billing/webhook
///
/// This handles subscription lifecycle events from Stripe
pub async fn webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<StatusCode> {
    // Get the signature from headers
    let signature = headers
        .get("Stripe-Signature")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::Authentication("Missing Stripe-Signature header".to_string()))?;

    // Verify signature
    // An empty secret would make any payload signed with an empty HMAC key verify.
    let webhook_secret = state
        .stripe
        .webhook_secret
        .as_ref()
        .filter(|secret| !secret.is_empty())
        .ok_or_else(|| {
            error!(
            "Stripe billing webhook received but STRIPE_BILLING_WEBHOOK_SECRET is not configured"
        );
            AppError::Internal("Webhook signature verification not configured".to_string())
        })?;

    verify_stripe_signature(webhook_secret, &body, signature)?;

    // Parse the event
    let event: StripeEvent = serde_json::from_slice(&body)
        .map_err(|e| AppError::BadRequest(format!("Invalid JSON: {}", e)))?;

    info!(event_type = %event.event_type, event_id = %event.id, "Processing Stripe billing webhook");

    let handled = matches!(
        event.event_type.as_str(),
        "checkout.session.completed"
            | "checkout.session.async_payment_succeeded"
            | "checkout.session.async_payment_failed"
            | "customer.subscription.created"
            | "customer.subscription.updated"
            | "customer.subscription.deleted"
            | "invoice.paid"
            | "invoice.payment_failed"
    );

    // Idempotency: atomically CLAIM the event id before processing.
    //
    // The claim records COMPLETION, not merely an attempt. Previously the row was
    // inserted, the handler ran, and the row was DELETEd only if the handler
    // returned `Err`. That compensation covers exactly one failure mode: a
    // crash, OOM kill, or a deploy rolling the container between the claim and
    // the handler left the claim committed with the work never done. Stripe then
    // retried for up to three days and every retry was answered "200 OK, already
    // processed" — silently discarding a paid invoice, a cancellation, or a
    // checkout completion, with a log line indistinguishable from ordinary
    // duplicate suppression.
    //
    // So: claim as 'processing'; mark 'done' only after the handler succeeds. A
    // duplicate is suppressed only when the existing row is 'done', or is
    // 'processing' and fresh enough to be a genuinely concurrent attempt. A
    // 'processing' row older than the stale window is a crashed attempt and is
    // re-claimed. Reprocessing is safe because the handlers are idempotent and
    // ordering-guarded (see `decide_subscription_event`).
    // Timestamp of OUR claim, used to release only our own claim later.
    let mut claim_token: Option<DateTime<Utc>> = None;

    if handled {
        let claimed: Option<(DateTime<Utc>,)> = sqlx::query_as(
            r#"
            INSERT INTO processed_stripe_events (event_id, status, claimed_at)
            VALUES ($1, 'processing', NOW())
            ON CONFLICT (event_id) DO UPDATE
                SET claimed_at = NOW()
                WHERE processed_stripe_events.status = 'processing'
                  AND processed_stripe_events.claimed_at < NOW() - ($2 || ' seconds')::INTERVAL
            RETURNING claimed_at
            "#,
        )
        .bind(&event.id)
        .bind(STRIPE_CLAIM_STALE_AFTER_SECS.to_string())
        .fetch_optional(state.db.pool())
        .await?;

        match claimed {
            Some((claimed_at,)) => claim_token = Some(claimed_at),
            None => {
                // We did not get the claim. Distinguish the two reasons, because
                // they need OPPOSITE responses: a finished event must be
                // acknowledged so Stripe stops retrying, while an event held by
                // an attempt that may have died must NOT be acknowledged — a
                // 200 there would tell Stripe the event was handled when nobody
                // is handling it, and the only thing that could still rescue it
                // is a later retry.
                let existing: Option<(String,)> = sqlx::query_as(
                    "SELECT status FROM processed_stripe_events WHERE event_id = $1",
                )
                .bind(&event.id)
                .fetch_optional(state.db.pool())
                .await?;

                return match existing.as_ref().map(|(s,)| s.as_str()) {
                    Some("done") => {
                        info!(event_id = %event.id, event_type = %event.event_type, "Skipping already-processed Stripe event");
                        Ok(StatusCode::OK)
                    }
                    _ => {
                        // Fresh 'processing' claim held by a concurrent attempt
                        // (or the row vanished under us). Ask Stripe to retry;
                        // if the holder died, the retry after the stale window
                        // takes the claim over.
                        warn!(
                            event_id = %event.id,
                            event_type = %event.event_type,
                            "Stripe event is claimed by an in-flight attempt; asking Stripe to retry"
                        );
                        Err(AppError::Conflict(
                            "Event is already being processed; retry shortly".to_string(),
                        ))
                    }
                };
            }
        }
    }

    // Handle different event types.
    let outcome: AppResult<()> = match event.event_type.as_str() {
        // A delayed payment method (SEPA, ACH) completes the session unpaid and
        // reports the money later as async_payment_succeeded: same linker.
        "checkout.session.completed" | "checkout.session.async_payment_succeeded" => {
            handle_checkout_completed(&state, &event).await
        }
        "checkout.session.async_payment_failed" => {
            handle_async_payment_failed(&state, &event).await
        }
        "customer.subscription.created" | "customer.subscription.updated" => {
            handle_subscription_updated(&state, &event).await
        }
        "customer.subscription.deleted" => handle_subscription_deleted(&state, &event).await,
        "invoice.paid" => handle_invoice_paid(&state, &event).await,
        "invoice.payment_failed" => handle_payment_failed(&state, &event).await,
        _ => {
            info!(event_type = %event.event_type, "Ignoring unhandled Stripe event");
            Ok(())
        }
    };

    // On a handler error, RELEASE the claim immediately so Stripe's retry is
    // reprocessed rather than skipped. This is now an optimisation rather than
    // the only safety net: even if this DELETE fails (or the process dies before
    // reaching it), the row is still 'processing' and the stale-claim window
    // above will let a later retry take it over.
    if let Err(e) = outcome {
        if let Some(token) = claim_token {
            // Release ONLY our own claim. Matching on `claimed_at` matters: if
            // this attempt outlived the stale window, a retry may already have
            // taken the claim over and be processing right now — deleting by
            // event_id alone would remove that live claim and let a third
            // delivery start the same work concurrently.
            if let Err(del) = sqlx::query(
                "DELETE FROM processed_stripe_events \
                 WHERE event_id = $1 AND status = 'processing' AND claimed_at = $2",
            )
            .bind(&event.id)
            .bind(token)
            .execute(state.db.pool())
            .await
            {
                error!(error = %del, event_id = %event.id, "Failed to release Stripe event claim after handler error; retry will wait for the stale-claim window");
            }
        }
        return Err(e);
    }

    if let Some(token) = claim_token {
        // Only NOW is the event actually processed. Until this commits, a retry
        // is allowed to take the claim over. Guarded on our own claim for the
        // same reason as the release above.
        if let Err(e) = sqlx::query(
            "UPDATE processed_stripe_events SET status = 'done' \
             WHERE event_id = $1 AND claimed_at = $2",
        )
        .bind(&event.id)
        .bind(token)
        .execute(state.db.pool())
        .await
        {
            // The work IS done; we simply failed to record that. A retry will
            // re-run the (idempotent, ordering-guarded) handler, which is the
            // safe direction to fail in.
            error!(error = %e, event_id = %event.id, "Failed to finalize Stripe event claim; event may be reprocessed");
        }

        // Opportunistically prune rows far beyond Stripe's retry window.
        if let Err(e) = sqlx::query(
            "DELETE FROM processed_stripe_events WHERE received_at < NOW() - INTERVAL '30 days'",
        )
        .execute(state.db.pool())
        .await
        {
            warn!(error = %e, "Failed to prune processed_stripe_events");
        }
        if let Err(e) = sqlx::query(
            "DELETE FROM stripe_checkout_sessions WHERE created_at < NOW() - INTERVAL '30 days'",
        )
        .execute(state.db.pool())
        .await
        {
            warn!(error = %e, "Failed to prune stripe_checkout_sessions");
        }
    }

    Ok(StatusCode::OK)
}

#[derive(Debug, Deserialize)]
struct StripeEvent {
    id: String,
    #[serde(rename = "type")]
    event_type: String,
    /// Stripe-side creation time (unix seconds); used as the ordering guard.
    #[serde(default)]
    created: i64,
    data: StripeEventData,
}

/// Stripe-side creation time of the event, falling back to "now" if absent so a
/// malformed event is treated as fresh rather than silently discarded as stale.
fn event_created_at(event: &StripeEvent) -> DateTime<Utc> {
    if event.created > 0 {
        DateTime::from_timestamp(event.created, 0).unwrap_or_else(Utc::now)
    } else {
        Utc::now()
    }
}

/// Billing fields of one organization, read under a row lock.
#[derive(Debug, Clone, sqlx::FromRow)]
struct StoredBilling {
    id: String,
    plan_tier: String,
    stripe_subscription_id: Option<String>,
    stripe_subscription_status: Option<String>,
    stripe_current_period_end: Option<DateTime<Utc>>,
    stripe_cancel_at_period_end: Option<bool>,
    stripe_last_event_at: Option<DateTime<Utc>>,
    stripe_superseded_subscription_ids: Vec<String>,
}

/// Columns of [`StoredBilling`]. Every reader that writes the row afterwards
/// adds `FOR NO KEY UPDATE`: it makes such writers wait for each other and does
/// not hold up inserts that reference the organization.
const STORED_BILLING: &str = "SELECT id, plan_tier, stripe_subscription_id, \
     stripe_subscription_status, stripe_current_period_end, stripe_cancel_at_period_end, \
     stripe_last_event_at, stripe_superseded_subscription_ids FROM organizations";

impl StoredBilling {
    /// The subscription the organization is on, unless it has ended.
    fn current_subscription(&self) -> Option<&str> {
        self.stripe_subscription_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .filter(|_| !subscription_has_ended(self.status()))
    }

    fn status(&self) -> &str {
        self.stripe_subscription_status.as_deref().unwrap_or("")
    }

    /// Whether a subscription ended without its first payment. The organization
    /// got no plan from it, so its end takes none away: the plan it has came from
    /// an operator, or from a subscription before.
    fn never_paid(&self, subscription_id: &str, status: &str) -> bool {
        let stored = self.stripe_subscription_id.as_deref() == Some(subscription_id);
        if stored {
            subscription_has_ended(status) && self.status() == "incomplete"
        } else {
            status == "incomplete_expired"
        }
    }
}

/// What Stripe says about one subscription: the object of an event, or the
/// answer of `GET /v1/subscriptions/{id}`.
#[derive(Debug, Clone)]
struct SubscriptionState {
    id: String,
    status: String,
    current_period_end: Option<DateTime<Utc>>,
    cancel_at_period_end: Option<bool>,
    /// The plan it gives (see [`resolve_plan_tier`]); None keeps the stored one.
    plan_tier: Option<String>,
}

impl SubscriptionState {
    fn from_stripe(subscription: &serde_json::Value, state: &AppState) -> Option<Self> {
        Some(Self {
            id: non_empty_str(&subscription["id"])?.to_string(),
            status: non_empty_str(&subscription["status"])?.to_string(),
            current_period_end: subscription_period_end(subscription)
                .and_then(|ts| DateTime::from_timestamp(ts, 0)),
            cancel_at_period_end: subscription["cancel_at_period_end"].as_bool(),
            plan_tier: resolve_plan_tier(subscription, state),
        })
    }

    fn has_ended(&self) -> bool {
        subscription_has_ended(&self.status)
    }

    /// Whether writing this state would change the row. `paid_plan` is the plan
    /// the stored subscription pays for.
    fn differs_from(&self, org: &StoredBilling, paid_plan: &str) -> bool {
        self.status != org.status()
            || self.current_period_end != org.stripe_current_period_end
            || self.cancel_at_period_end.unwrap_or(false)
                != org.stripe_cancel_at_period_end.unwrap_or(false)
            || self.plan_tier.as_deref().is_some_and(|t| t != paid_plan)
    }
}

/// What to do with a subscription event for one organization.
#[derive(Debug, PartialEq, Eq)]
enum EventDecision {
    Apply,
    /// Older than what is stored, or about another subscription.
    Ignore,
    /// Created in the same second as the last applied event and saying something
    /// else: only Stripe knows which of the two is the later one.
    ReadAgain,
}

/// Stripe delivers events in any order, repeats them for days, and dates them in
/// whole seconds. These rules bring every order to the same end.
fn decide_subscription_event(
    org: &StoredBilling,
    paid_plan: &str,
    incoming: &SubscriptionState,
    known_to_have_ended: bool,
    event_time: DateTime<Utc>,
) -> EventDecision {
    // Final: nothing Stripe sent before the end may bring it back.
    if known_to_have_ended && !incoming.has_ended() {
        return EventDecision::Ignore;
    }
    if org
        .stripe_last_event_at
        .is_some_and(|last| last > event_time)
    {
        return EventDecision::Ignore;
    }
    let same_second = org.stripe_last_event_at == Some(event_time);

    if org.stripe_subscription_id.as_deref() == Some(incoming.id.as_str()) {
        if incoming.has_ended() {
            return EventDecision::Apply;
        }
        // A subscription starts `incomplete` and never returns to it.
        if incoming.status == "incomplete" && !matches!(org.status(), "" | "incomplete") {
            return EventDecision::Ignore;
        }
        return if same_second && incoming.differs_from(org, paid_plan) {
            EventDecision::ReadAgain
        } else {
            EventDecision::Apply
        };
    }

    // A checkout reuses the org's customer, so one customer can hold the current
    // subscription and the one replacing it. An event for the other one must not
    // take over the org: before checkout.session.completed it would hide the
    // subscription that checkout has to cancel.
    if org.current_subscription().is_some() || is_terminal_subscription_status(&incoming.status) {
        return EventDecision::Ignore;
    }
    if same_second {
        EventDecision::ReadAgain
    } else {
        EventDecision::Apply
    }
}

/// The plan the organization's subscription pays for, when an operator set its
/// plan by hand (table `operator_plans`); None when Stripe owns the plan.
///
/// Read after the row lock, in a statement of its own: only then does it see
/// what the transaction that held the lock before has written.
async fn operator_paid_plan(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: &str,
) -> AppResult<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT paid_plan_tier FROM operator_plans WHERE organization_id = $1")
            .bind(org_id)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

/// The plan to store when Stripe says the subscription now gives `paid`.
///
/// A plan an operator set stays. It is Stripe's again as soon as the
/// subscription pays for exactly that plan.
async fn plan_after_stripe(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &StoredBilling,
    paid: Option<&str>,
) -> AppResult<String> {
    let Some(paid) = paid else {
        return Ok(org.plan_tier.clone());
    };
    if operator_paid_plan(tx, &org.id).await?.is_none() {
        return Ok(paid.to_string());
    }
    if paid == org.plan_tier {
        forget_operator_plan(tx, &org.id).await?;
    } else {
        sqlx::query("UPDATE operator_plans SET paid_plan_tier = $2 WHERE organization_id = $1")
            .bind(&org.id)
            .bind(paid)
            .execute(&mut **tx)
            .await?;
        info!(org_id = %org.id, plan_tier = %org.plan_tier, paid_plan_tier = %paid,
            "Keeping the plan an operator set");
    }
    Ok(org.plan_tier.clone())
}

/// Hand the organization's plan back to Stripe.
pub(crate) async fn forget_operator_plan(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: &str,
) -> AppResult<()> {
    sqlx::query("DELETE FROM operator_plans WHERE organization_id = $1")
        .bind(org_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The live subscription of an organization, and the plan its price stands for.
pub(crate) struct PaidPlan {
    subscription_id: String,
    /// None: the price is not one of this server's.
    plan_tier: Option<String>,
}

/// The subscription an organization pays with, unless it has none.
fn paying_subscription(org: &crate::models::Organization) -> Option<&str> {
    let status = org.stripe_subscription_status.as_deref().unwrap_or("");
    org.stripe_subscription_id
        .as_deref()
        .filter(|_| !is_terminal_subscription_status(status) && status != "incomplete")
}

/// Ask Stripe what the organization pays for, before an operator's plan is stored
/// over it. The stored plan cannot tell: an operator may have set that one too.
/// None when there is no live subscription, or no key to ask with.
pub(crate) async fn read_paid_plan(state: &AppState, org_id: &str) -> AppResult<Option<PaidPlan>> {
    let org: Option<crate::models::Organization> = sqlx::query_as(concat!(
        "SELECT ",
        crate::models::columns!(organizations),
        " FROM organizations WHERE id = $1"
    ))
    .bind(org_id)
    .fetch_optional(state.db.pool())
    .await?;
    let Some(subscription_id) = org.as_ref().and_then(paying_subscription) else {
        return Ok(None);
    };
    if state.stripe.secret_key.is_none() {
        return Ok(None);
    }
    let plan_tier = match fetch_subscription(state, subscription_id).await {
        Ok(Some(subscription)) => resolve_plan_tier(&subscription, state),
        Ok(None) => Some("free".to_string()),
        Err(e) => {
            error!(org_id = %org_id, subscription_id = %subscription_id, error = %e,
                "Could not read what an organization pays for; its plan was not changed");
            return Err(AppError::Busy {
                message: "Stripe could not be asked what this organization pays for, so its plan \
                          was not changed. Please try again shortly."
                    .to_string(),
                retry_after_secs: 10,
            });
        }
    };
    Ok(Some(PaidPlan {
        subscription_id: subscription_id.to_string(),
        plan_tier,
    }))
}

/// Note that an operator set the organization's plan, so that Stripe events
/// leave it alone. `org` is the row before the change, read under its lock, and
/// `at_stripe` what [`read_paid_plan`] found before that.
pub(crate) async fn remember_operator_plan(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &crate::models::Organization,
    plan_tier: &str,
    at_stripe: Option<PaidPlan>,
) -> AppResult<()> {
    let paying = paying_subscription(org);
    let pays = paying.is_some();
    let at_stripe = match at_stripe {
        Some(read) if paying == Some(read.subscription_id.as_str()) => read.plan_tier,
        Some(_) => {
            return Err(AppError::Conflict(
                "The organization's billing changed at the same moment. Please try again."
                    .to_string(),
            ))
        }
        None => None,
    };
    let stored = operator_paid_plan(tx, &org.id).await?;
    let paid = match at_stripe.or(stored) {
        Some(paid) => paid,
        // No price stands for `enterprise`, so that one was set by hand before.
        None if pays && org.plan_tier != "enterprise" => org.plan_tier.clone(),
        None => "free".to_string(),
    };
    if paid == plan_tier {
        return forget_operator_plan(tx, &org.id).await;
    }
    sqlx::query(
        "INSERT INTO operator_plans (organization_id, paid_plan_tier) VALUES ($1, $2) \
         ON CONFLICT (organization_id) DO UPDATE \
             SET paid_plan_tier = EXCLUDED.paid_plan_tier, set_at = NOW()",
    )
    .bind(&org.id)
    .bind(&paid)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Write what Stripe says about the organization's subscription.
///
/// An ended subscription leaves the row: the website reads any stored id as a
/// subscription that can be managed. An `unpaid` one stays, although it gives no
/// paid plan: it still exists at Stripe, the customer can pay it in the portal,
/// and a new checkout or a delete has to cancel it.
async fn write_subscription_state(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &StoredBilling,
    subscription: &SubscriptionState,
    event_time: Option<DateTime<Utc>>,
) -> AppResult<()> {
    let paid = subscription
        .plan_tier
        .as_deref()
        .filter(|_| !org.never_paid(&subscription.id, &subscription.status));
    let plan_tier = plan_after_stripe(tx, org, paid).await?;
    let id = (!subscription.has_ended()).then_some(subscription.id.as_str());
    sqlx::query(
        r#"
        UPDATE organizations
        SET stripe_subscription_id = $2,
            stripe_subscription_status = $3,
            stripe_current_period_end = $4,
            stripe_cancel_at_period_end = $5,
            plan_tier = $6,
            stripe_last_event_at = COALESCE($7, stripe_last_event_at),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(&org.id)
    .bind(id)
    .bind(&subscription.status)
    .bind(subscription.current_period_end)
    .bind(subscription.cancel_at_period_end)
    .bind(&plan_tier)
    .bind(event_time)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn remember_ended_subscription(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    subscription_id: &str,
) -> AppResult<()> {
    sqlx::query(
        "INSERT INTO stripe_ended_subscriptions (subscription_id) VALUES ($1) \
         ON CONFLICT (subscription_id) DO NOTHING",
    )
    .bind(subscription_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn subscription_known_to_have_ended(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    subscription_id: &str,
) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM stripe_ended_subscriptions WHERE subscription_id = $1)",
    )
    .bind(subscription_id)
    .fetch_one(&mut **tx)
    .await?)
}

#[derive(Debug, Deserialize)]
struct StripeEventData {
    object: serde_json::Value,
}

fn non_empty_str(value: &serde_json::Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Handle checkout.session.completed and checkout.session.async_payment_succeeded
///
/// Links the paying Stripe customer and subscription to the organization that
/// `metadata.spooled_org_id` names, and cancels the subscription this one replaces.
/// The payer can change none of the metadata: `POST /billing/checkout` sets it for the
/// authenticated organization, and on a Payment Link the operator does, in Stripe.
///
/// Nothing else names an organization. `client_reference_id` is a part of the link's
/// address and the email is what the payer types, so with them a stranger could attach
/// their subscription to an organization of somebody else.
async fn handle_checkout_completed(state: &AppState, event: &StripeEvent) -> AppResult<()> {
    let session = &event.data.object;

    // Reject unpaid / incomplete checkouts before linking anything. A delayed
    // payment method (SEPA, ACH) completes the session `unpaid`; the money is
    // reported by checkout.session.async_payment_succeeded, which links then.
    // Empty payment_status kept for older fixtures / partial payloads.
    let payment_status = session["payment_status"].as_str().unwrap_or("");
    if !matches!(payment_status, "paid" | "no_payment_required" | "") {
        info!(
            payment_status = %payment_status,
            event_id = %event.id,
            event_type = %event.event_type,
            "Checkout not paid yet; linking waits for checkout.session.async_payment_succeeded"
        );
        return Ok(());
    }

    let customer_id = session["customer"].as_str();
    let subscription_id = session["subscription"].as_str();
    let Some(org_id) = non_empty_str(&session["metadata"][CHECKOUT_ORG_METADATA_KEY]) else {
        // Of a Payment Link, or of another product on the same Stripe account.
        warn!(
            event_id = %event.id,
            customer_id = customer_id,
            subscription_id = subscription_id,
            payment_link = session["payment_link"].as_str(),
            "A checkout was paid that names no organization, so nothing was changed. If it was \
             meant for one, link it with PATCH /api/v1/admin/organizations/{{id}} \
             (stripe_customer_id and stripe_subscription_id), or cancel and refund it in Stripe"
        );
        return Ok(());
    };
    let Some(customer_id) = customer_id else {
        warn!(event_id = %event.id, "Ignoring checkout session without a customer");
        return Ok(());
    };
    let session_id = session["id"].as_str().unwrap_or("");
    link_own_checkout(
        state,
        event,
        org_id,
        session_id,
        customer_id,
        subscription_id,
    )
    .await
}

/// What a paid checkout found when it came to link its subscription.
enum CheckoutLink {
    Linked,
    /// The organization was deleted, or never existed here.
    NoOrganization,
    /// The checkout is older than the last billing event applied to the
    /// organization, or its payment arrived long after the purchase. The organization
    /// is on `current` (None: on no live subscription).
    Late {
        current: Option<String>,
    },
    /// A later checkout replaced this one, or its subscription has ended.
    Outdated,
}

/// Link a paid checkout that names its organization in its metadata.
///
/// The customer has paid, so every way out of here either gives the
/// organization the subscription or stops it from charging again.
async fn link_own_checkout(
    state: &AppState,
    event: &StripeEvent,
    org_id: &str,
    session_id: &str,
    customer_id: &str,
    subscription_id: Option<&str>,
) -> AppResult<()> {
    let Some(subscription_id) = subscription_id else {
        warn!(org_id = %org_id, event_id = %event.id, "Ignoring checkout session without a subscription");
        return Ok(());
    };
    let event_time = event_created_at(event);
    let link = |allow_late| CheckoutToLink {
        org_id,
        customer_id,
        subscription_id,
        event_time,
        delayed: event.event_type == "checkout.session.async_payment_succeeded",
        allow_late,
    };

    let mut outcome = link_checkout(state, link(None)).await?;
    if let CheckoutLink::Late { current } = outcome {
        // The clock of the last event cannot tell which of two subscriptions the
        // customer bought last: the event that moved it may belong to the older
        // one (a renewal, or a change in the portal). Stripe knows.
        let bought = require_subscription(state, subscription_id).await?;
        let replaces_current = match current.as_deref() {
            None => true,
            Some(current) => match fetch_subscription(state, current).await? {
                None => true,
                // Only one that pays can win against this checkout, which is paid. A
                // newer one can also be an attempt whose first payment failed.
                Some(other) => {
                    !matches!(
                        other["status"].as_str(),
                        Some("active" | "trialing" | "past_due")
                    ) || other["created"].as_i64() < bought["created"].as_i64()
                }
            },
        };
        outcome = if subscription_has_ended(bought["status"].as_str().unwrap_or("")) {
            CheckoutLink::Outdated
        } else if replaces_current {
            link_checkout(state, link(Some(current))).await?
        } else {
            supersede_subscription(state, org_id, subscription_id).await?;
            error!(org_id = %org_id, session_id = %session_id, subscription_id = %subscription_id,
                event_id = %event.id,
                "A checkout was paid after the organization had bought a newer subscription. The \
                 older one is canceled; check in Stripe whether to refund its payment");
            CheckoutLink::Outdated
        };
    }

    match outcome {
        CheckoutLink::Linked => {
            info!(org_id = %org_id, customer_id = %customer_id, subscription_id = %subscription_id,
                "Linked a paid checkout to its organization");
            // Event order is not guaranteed: customer.subscription.created often arrives
            // before the checkout links its customer and cannot be applied then. Read the
            // subscription from Stripe now, so the plan is right as soon as it is paid.
            if let Err(e) = reconcile_org_from_subscription_id(state, org_id, subscription_id).await
            {
                // An error answer makes Stripe send the event again: the customer has paid,
                // and swallowing this could leave them on the free tier.
                warn!(org_id = %org_id, subscription_id = %subscription_id, error = %e,
                    "Failed to read the subscription of a paid checkout; requesting Stripe retry");
                return Err(e);
            }
            // The other open pages of this organization would sell it a second plan.
            expire_open_checkouts(state, org_id, Some(session_id)).await?;
        }
        CheckoutLink::Outdated => {
            info!(org_id = %org_id, subscription_id = %subscription_id, event_id = %event.id,
                "Not linking a checkout: a later one replaced it, or its subscription has ended");
        }
        CheckoutLink::NoOrganization => {
            return stop_checkout_without_organization(
                state,
                event,
                org_id,
                session_id,
                subscription_id,
            )
            .await;
        }
        CheckoutLink::Late { .. } => {
            return Err(AppError::Conflict(
                "The organization's billing changed while the checkout was linked; retry shortly"
                    .to_string(),
            ));
        }
    }

    // Also when nothing was linked, so that a repeated event finishes a cancel
    // an earlier attempt recorded but could not complete.
    cancel_superseded_subscriptions(state, org_id).await
}

struct CheckoutToLink<'a> {
    org_id: &'a str,
    customer_id: &'a str,
    subscription_id: &'a str,
    event_time: DateTime<Utc>,
    /// The payment arrived days after the purchase (a bank debit), so the time of
    /// the event does not tell when it was bought.
    delayed: bool,
    /// Link although a later event was applied, if the organization is still on
    /// this subscription (the one the checkout was compared with).
    allow_late: Option<Option<String>>,
}

async fn link_checkout(state: &AppState, checkout: CheckoutToLink<'_>) -> AppResult<CheckoutLink> {
    let subscription_id = checkout.subscription_id;
    let mut tx = state.db.pool().begin().await?;
    let org: Option<StoredBilling> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{STORED_BILLING} WHERE id = $1 AND plan_tier <> 'deleted' FOR NO KEY UPDATE"
    )))
    .bind(checkout.org_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(org) = org else {
        return Ok(CheckoutLink::NoOrganization);
    };
    let is_current = org.stripe_subscription_id.as_deref() == Some(subscription_id);
    let was_replaced = org
        .stripe_superseded_subscription_ids
        .iter()
        .any(|id| id == subscription_id);
    if (was_replaced && !is_current)
        || subscription_known_to_have_ended(&mut tx, subscription_id).await?
    {
        return Ok(CheckoutLink::Outdated);
    }
    let current = org.current_subscription().map(str::to_string);
    let late = org
        .stripe_last_event_at
        .is_some_and(|last| last > checkout.event_time)
        || (checkout.delayed && current.is_some());
    if late && !is_current && checkout.allow_late.as_ref() != Some(&current) {
        return Ok(CheckoutLink::Late { current });
    }

    // The subscription this checkout replaces is written down in the statement
    // that forgets it, and dropped from the list only once Stripe confirms the
    // cancel: a failed or interrupted cancel is repeated with the event instead
    // of leaving the customer billed twice.
    let replaced = current
        .filter(|id| id != subscription_id && !org.stripe_superseded_subscription_ids.contains(id));
    sqlx::query(
        r#"
        UPDATE organizations
        SET stripe_customer_id = $2,
            stripe_subscription_id = $3,
            -- The status of the subscription before this one says nothing about it.
            stripe_subscription_status = CASE
                WHEN stripe_subscription_id = $3 THEN stripe_subscription_status
            END,
            stripe_superseded_subscription_ids = CASE
                WHEN $4::TEXT IS NULL THEN stripe_superseded_subscription_ids
                ELSE array_append(stripe_superseded_subscription_ids, $4)
            END,
            stripe_last_event_at = GREATEST(stripe_last_event_at, $5),
            updated_at = NOW()
        WHERE id = $1
        "#,
    )
    .bind(&org.id)
    .bind(checkout.customer_id)
    .bind(subscription_id)
    .bind(replaced)
    .bind(checkout.event_time)
    .execute(&mut *tx)
    .await?;
    if !is_current {
        // The organization bought a plan: from here on it has what it pays for.
        forget_operator_plan(&mut tx, &org.id).await?;
    } else {
        // The event of the subscription came first and has linked it. A plan that an
        // operator set after the purchase stays, also when this event is repeated.
        sqlx::query("DELETE FROM operator_plans WHERE organization_id = $1 AND set_at < $2")
            .bind(&org.id)
            .bind(checkout.event_time)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(CheckoutLink::Linked)
}

/// Put a subscription on the organization's list of subscriptions to cancel.
async fn supersede_subscription(
    state: &AppState,
    org_id: &str,
    subscription_id: &str,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE organizations \
         SET stripe_superseded_subscription_ids = \
                 array_append(stripe_superseded_subscription_ids, $2), \
             updated_at = NOW() \
         WHERE id = $1 \
           AND stripe_subscription_id IS DISTINCT FROM $2 \
           AND NOT ($2 = ANY(stripe_superseded_subscription_ids))",
    )
    .bind(org_id)
    .bind(subscription_id)
    .execute(state.db.pool())
    .await?;
    Ok(())
}

/// A checkout was paid for an organization that is deleted: end its subscription,
/// which would otherwise charge the customer every period for nothing.
///
/// Only for a session this server created (see `stripe_checkout_sessions`):
/// another install on the same Stripe account receives the same events, and its
/// organizations do not exist here either. The payment already taken is not
/// refunded here; the error log names what an operator needs for that.
async fn stop_checkout_without_organization(
    state: &AppState,
    event: &StripeEvent,
    org_id: &str,
    session_id: &str,
    subscription_id: &str,
) -> AppResult<()> {
    let ours: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM stripe_checkout_sessions \
         WHERE session_id = $1 AND organization_id = $2)",
    )
    .bind(session_id)
    .bind(org_id)
    .fetch_one(state.db.pool())
    .await?;
    if !ours {
        error!(org_id = %org_id, session_id = %session_id, subscription_id = %subscription_id,
            event_id = %event.id,
            "A checkout was paid for an organization that does not exist here, and this server did \
             not create the session. Nothing was canceled; check the subscription in Stripe");
        return Ok(());
    }
    cancel_stripe_subscription(state, subscription_id).await?;
    error!(org_id = %org_id, session_id = %session_id, subscription_id = %subscription_id,
        event_id = %event.id,
        "A checkout was paid for a deleted organization. Its subscription was canceled; refund \
         the payment in Stripe");
    Ok(())
}

/// Cancel the subscriptions that checkouts replaced for this organization, forgetting
/// each one once Stripe confirms. The one place where unused time is credited
/// ([`cancel_replaced_subscription`]).
///
/// Returns the first failure, so the webhook answers 5xx and Stripe redelivers
/// the event; the redelivery tries the remaining cancels again.
async fn cancel_superseded_subscriptions(state: &AppState, org_id: &str) -> AppResult<()> {
    let row: Option<(Vec<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT stripe_superseded_subscription_ids, stripe_subscription_id, \
                CASE WHEN stripe_subscription_status = 'active' THEN stripe_customer_id END \
         FROM organizations WHERE id = $1",
    )
    .bind(org_id)
    .fetch_optional(state.db.pool())
    .await?;
    let Some((superseded, current, paying_customer)) = row else {
        // The organization was deleted. Delete already canceled this list
        // (see `cancel_subscription_before_org_delete`), so a checkout retry
        // has nothing left to cancel and must ACK rather than retry for days.
        return Ok(());
    };

    let mut failure = None;
    for subscription_id in superseded {
        if current.as_deref() == Some(subscription_id.as_str()) {
            // It became the organization's subscription again: never cancel
            // the subscription the organization is on.
            warn!(org_id = %org_id, subscription_id = %subscription_id,
                "Superseded subscription is the organization's current one again; not canceling it");
        } else {
            info!(org_id = %org_id, subscription_id = %subscription_id,
                "Canceling the subscription a checkout replaced");
            if let Err(e) =
                cancel_replaced_subscription(state, &subscription_id, paying_customer.as_deref())
                    .await
            {
                error!(org_id = %org_id, subscription_id = %subscription_id, error = %e,
                    "Failed to cancel a superseded subscription; Stripe will redeliver the event to retry");
                failure.get_or_insert(e);
                continue;
            }
        }
        forget_superseded_subscription(state, &subscription_id).await?;
    }

    match failure {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Drop a subscription from every organization's list of subscriptions to
/// cancel: it was canceled, or Stripe reported it deleted.
async fn forget_superseded_subscription(state: &AppState, subscription_id: &str) -> AppResult<()> {
    sqlx::query(
        "UPDATE organizations \
         SET stripe_superseded_subscription_ids = array_remove(stripe_superseded_subscription_ids, $1) \
         WHERE $1 = ANY(stripe_superseded_subscription_ids)",
    )
    .bind(subscription_id)
    .execute(state.db.pool())
    .await?;
    Ok(())
}

/// Handle subscription created/updated events
async fn handle_subscription_updated(state: &AppState, event: &StripeEvent) -> AppResult<()> {
    let object = &event.data.object;
    let Some(customer_id) = object["customer"].as_str() else {
        return Ok(());
    };
    let Some(incoming) = SubscriptionState::from_stripe(object, state) else {
        return Ok(());
    };
    let event_time = event_created_at(event);

    let mut applied = Vec::new();
    let mut read_again = Vec::new();
    let mut tx = state.db.pool().begin().await?;
    let orgs: Vec<StoredBilling> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        // Never resurrect a soft-deleted org (plan_tier is its tombstone).
        "{STORED_BILLING} WHERE stripe_customer_id = $1 AND plan_tier <> 'deleted' \
         ORDER BY id FOR NO KEY UPDATE"
    )))
    .bind(customer_id)
    .fetch_all(&mut *tx)
    .await?;
    let ended = if incoming.has_ended() {
        remember_ended_subscription(&mut tx, &incoming.id).await?;
        true
    } else {
        subscription_known_to_have_ended(&mut tx, &incoming.id).await?
    };
    for org in orgs {
        let paid = operator_paid_plan(&mut tx, &org.id)
            .await?
            .unwrap_or_else(|| org.plan_tier.clone());
        match decide_subscription_event(&org, &paid, &incoming, ended, event_time) {
            EventDecision::Ignore => {}
            // Without a key Stripe cannot be asked: the later delivery wins.
            EventDecision::ReadAgain if state.stripe.secret_key.is_some() => {
                read_again.push(org.id)
            }
            EventDecision::Apply | EventDecision::ReadAgain => {
                write_subscription_state(&mut tx, &org, &incoming, Some(event_time)).await?;
                applied.push(org.id);
            }
        }
    }
    tx.commit().await?;

    // plan_tier feeds the 60s-cached rate-limit bucket; drop it so a
    // downgrade takes effect now rather than up to a minute later.
    for org_id in &applied {
        invalidate_org_rate_limits(state.cache.as_ref(), org_id).await;
    }
    for org_id in &read_again {
        info!(org_id = %org_id, subscription_id = %incoming.id, event_id = %event.id,
            "Two different subscription events of the same second; reading the subscription from Stripe");
        reconcile_org_from_subscription_id(state, org_id, &incoming.id).await?;
    }

    if applied.is_empty() && read_again.is_empty() {
        // No org linked to this customer yet (event arrived before
        // checkout.session.completed): ask Stripe to retry until the
        // linkage exists. Without the retry this event is dropped forever and a
        // paying customer can be stuck on the free tier. Orphaned customers
        // (superseded > 24h ago) are ACKed to stop pointless retries.
        if !org_linked_to_customer(state, customer_id).await?
            && should_request_retry_for_unlinked(event_time)
        {
            return Err(retry_until_linked(event, customer_id));
        }

        // Org exists but the event is an old one or for a subscription the org
        // is not on, or the customer is orphaned: ACK.
        info!(
            customer_id = %customer_id,
            subscription_id = %incoming.id,
            status = %incoming.status,
            plan_tier = ?incoming.plan_tier,
            event_id = %event.id,
            "Ignoring stale subscription event or one for a subscription the org is not on"
        );
    } else {
        info!(
            customer_id = %customer_id,
            status = %incoming.status,
            plan_tier = ?incoming.plan_tier,
            "Updated subscription status"
        );
    }

    Ok(())
}

/// Read one subscription from Stripe that has to exist there.
async fn require_subscription(
    state: &AppState,
    subscription_id: &str,
) -> AppResult<serde_json::Value> {
    fetch_subscription(state, subscription_id)
        .await?
        .ok_or_else(|| {
            AppError::Internal(format!(
                "Stripe does not know subscription {subscription_id}"
            ))
        })
}

/// Read one subscription from Stripe; None when Stripe does not know it.
async fn fetch_subscription(
    state: &AppState,
    subscription_id: &str,
) -> AppResult<Option<serde_json::Value>> {
    fetch_subscription_with(state, subscription_id, "").await
}

/// [`fetch_subscription`] with the parameters in `query`.
async fn fetch_subscription_with(
    state: &AppState,
    subscription_id: &str,
    query: &str,
) -> AppResult<Option<serde_json::Value>> {
    let stripe_secret = state
        .stripe
        .secret_key
        .as_ref()
        .ok_or_else(|| AppError::Internal("Stripe is not configured".to_string()))?;

    let response = stripe_http_client()?
        .get(stripe_api_url(&format!(
            "/v1/subscriptions/{subscription_id}{query}"
        )))
        .header("Authorization", format!("Bearer {}", stripe_secret))
        .send()
        .await
        .map_err(|e| {
            AppError::Internal(format!("Failed to fetch subscription from Stripe: {}", e))
        })?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(AppError::Internal(format!(
            "Stripe subscription fetch failed: {}",
            error_text
        )));
    }
    response
        .json()
        .await
        .map(Some)
        .map_err(|e| AppError::Internal(format!("Failed to parse Stripe subscription JSON: {}", e)))
}

/// How often a subscription is read again because the organization's row changed
/// while Stripe was answering.
const RECONCILE_ATTEMPTS: usize = 3;

/// Fetch the Stripe subscription object and use it to update the organization's billing fields.
///
/// This is used to repair the common webhook ordering issue where subscription events arrive
/// before checkout.session.completed links stripe_customer_id to the org, and to settle two
/// events of the same second.
///
/// An event can be applied while Stripe answers, and the answer may be older than that event.
/// So the answer is written only onto the row as it was before the question.
pub(crate) async fn reconcile_org_from_subscription_id(
    state: &AppState,
    org_id: &str,
    subscription_id: &str,
) -> AppResult<()> {
    for _ in 0..RECONCILE_ATTEMPTS {
        let before: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT updated_at FROM organizations WHERE id = $1 AND plan_tier <> 'deleted'",
        )
        .bind(org_id)
        .fetch_optional(state.db.pool())
        .await?;
        let Some(before) = before else {
            return Ok(());
        };
        let subscription = require_subscription(state, subscription_id).await?;
        let Some(incoming) = SubscriptionState::from_stripe(&subscription, state) else {
            return Err(AppError::Internal(
                "Stripe answered a subscription without id or status".to_string(),
            ));
        };

        let mut tx = state.db.pool().begin().await?;
        let org: Option<StoredBilling> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "{STORED_BILLING} WHERE id = $1 AND plan_tier <> 'deleted' AND updated_at = $2 \
             FOR NO KEY UPDATE"
        )))
        .bind(org_id)
        .bind(before)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(org) = org else {
            continue;
        };
        if org
            .current_subscription()
            .is_some_and(|current| current != subscription_id)
        {
            info!(org_id = %org_id, subscription_id = %subscription_id,
                "The organization is on another subscription now; not applying this one");
            return Ok(());
        }
        if incoming.has_ended() {
            remember_ended_subscription(&mut tx, subscription_id).await?;
        } else if subscription_known_to_have_ended(&mut tx, subscription_id).await? {
            return Ok(());
        }
        if let Some(customer_id) = subscription["customer"].as_str() {
            sqlx::query("UPDATE organizations SET stripe_customer_id = $2 WHERE id = $1")
                .bind(org_id)
                .bind(customer_id)
                .execute(&mut *tx)
                .await?;
        }
        write_subscription_state(&mut tx, &org, &incoming, None).await?;
        tx.commit().await?;

        // plan_tier drives the org's rate-limit bucket, which is cached for 60s.
        // Without this, a downgrade (or a cancellation) leaves the paid rps/burst in
        // force for up to a minute.
        invalidate_org_rate_limits(state.cache.as_ref(), org_id).await;

        info!(
            org_id = %org_id,
            subscription_id = %subscription_id,
            status = %incoming.status,
            plan_tier = ?incoming.plan_tier,
            "Reconciled org billing from Stripe subscription"
        );
        return Ok(());
    }
    Err(AppError::Conflict(
        "The organization's billing keeps changing while it is read from Stripe; retry shortly"
            .to_string(),
    ))
}

/// How long finding out whether the unused time was paid may take. After it the
/// subscription is canceled without a credit.
const CREDIT_CHECK_TIMEOUT: Duration = Duration::from_secs(8);

/// The Stripe API version [`unused_time_was_paid`] reads its objects in, so that a
/// change of the account's version cannot give a field another meaning.
const CREDIT_CHECK_STRIPE_VERSION: &str = "2025-03-31.basil";

/// Cancel a subscription that another one replaced, and let Stripe credit the rest of
/// its period to the balance of the same customer, which pays for the next invoices.
/// A balance is never paid out.
///
/// The credit is given only for a period that was certainly paid
/// ([`unused_time_was_paid`]) and to `customer`, who pays for the new subscription. Any
/// doubt, error or delay means a cancel without it: the change of the plan never waits
/// for a credit. Stripe ends a subscription once, so repeated events, two servers or a
/// restart between the calls cannot credit it twice (idempotency keys have no effect
/// on a DELETE).
async fn cancel_replaced_subscription(
    state: &AppState,
    subscription_id: &str,
    customer: Option<&str>,
) -> AppResult<()> {
    let paid = tokio::time::timeout(
        CREDIT_CHECK_TIMEOUT,
        unused_time_was_paid(state, subscription_id, customer),
    )
    .await
    .unwrap_or_else(|_| Err("Stripe did not answer in time".to_string()));
    match paid {
        Ok(()) => {
            let credit = "?prorate=true&invoice_now=true";
            match delete_stripe_subscription(state, subscription_id, credit).await {
                Ok(()) => {
                    info!(subscription_id = %subscription_id,
                        "The unused time of a replaced subscription was credited");
                    return Ok(());
                }
                Err(e) => {
                    warn!(subscription_id = %subscription_id, error = %e,
                        "Stripe did not cancel a replaced subscription with a credit; canceling it without");
                }
            }
        }
        Err(reason) => {
            info!(subscription_id = %subscription_id, reason = %reason,
                "Canceling a replaced subscription without a credit");
        }
    }
    cancel_stripe_subscription(state, subscription_id).await
}

/// Whether `customer` paid in full, by card or bank, for the period the subscription is
/// in, and the money is still here. `Err` says what speaks against it.
async fn unused_time_was_paid(
    state: &AppState,
    subscription_id: &str,
    customer: Option<&str>,
) -> Result<(), String> {
    let customer = customer.ok_or("the new subscription is not active")?;
    let subscription = read_for_credit(
        state,
        &format!("/v1/subscriptions/{subscription_id}?expand%5B%5D=latest_invoice.payments"),
    )
    .await?;
    let (payment_intent, amount) =
        payment_of_running_period(&subscription, customer, Utc::now().timestamp())?;
    let payment = read_for_credit(
        state,
        &format!("/v1/payment_intents/{payment_intent}?expand%5B%5D=latest_charge"),
    )
    .await?;
    payment_still_stands(&payment, amount)?;
    Ok(())
}

async fn read_for_credit(state: &AppState, path: &str) -> Result<serde_json::Value, String> {
    let secret = state.stripe.secret_key.as_ref().ok_or("no Stripe key")?;
    let client = stripe_http_client().map_err(|e| e.to_string())?;
    let response = client
        .get(stripe_api_url(path))
        .header("Authorization", format!("Bearer {secret}"))
        .header("Stripe-Version", CREDIT_CHECK_STRIPE_VERSION)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.without_url().to_string())?;
    response
        .json()
        .await
        .map_err(|e| e.without_url().to_string())
}

/// The only element of a Stripe list, if the list is there and has exactly one.
fn only_one(list: &serde_json::Value) -> Option<&serde_json::Value> {
    match list["data"].as_array()?.as_slice() {
        [one] if list["has_more"] == false => Some(one),
        _ => None,
    }
}

/// The payment intent, and its amount, that paid for the period `subscription` is in.
///
/// Everything has to be there and as expected. What a customer paid from their balance,
/// with a discount, by hand or for another price is not credited: the credit that
/// Stripe works out could then be more than the money that came in.
fn payment_of_running_period<'a>(
    subscription: &'a serde_json::Value,
    customer: &str,
    now: i64,
) -> Result<(&'a str, i64), &'static str> {
    let ensure = |holds: bool, doubt| if holds { Ok(()) } else { Err(doubt) };
    ensure(subscription["customer"] == customer, "another customer")?;
    ensure(subscription["status"] == "active", "not active")?;
    ensure(
        subscription["pause_collection"].is_null(),
        "its payments are paused",
    )?;
    ensure(
        subscription["trial_end"]
            .as_i64()
            .is_none_or(|end| end <= now),
        "in a trial",
    )?;

    let item = only_one(&subscription["items"]).ok_or("not exactly one item")?;
    let price = &item["price"];
    ensure(
        price["billing_scheme"] == "per_unit" && price["recurring"]["usage_type"] == "licensed",
        "not a fixed price",
    )?;
    let full_price = price["unit_amount"]
        .as_i64()
        .zip(item["quantity"].as_i64())
        .and_then(|(amount, quantity)| amount.checked_mul(quantity))
        .filter(|amount| *amount > 0)
        .ok_or("no price")?;
    let (start, end) = (
        item["current_period_start"].as_i64().ok_or("no period")?,
        item["current_period_end"].as_i64().ok_or("no period")?,
    );
    ensure(start <= now && now < end, "its period is over")?;

    let invoice = &subscription["latest_invoice"];
    ensure(
        invoice["status"] == "paid",
        "its last invoice is not a paid one",
    )?;
    ensure(
        invoice["currency"].is_string() && invoice["currency"] == price["currency"],
        "another currency",
    )?;
    let line = only_one(&invoice["lines"]).ok_or("its last invoice has not exactly one line")?;
    ensure(
        line["period"]["start"] == start && line["period"]["end"] == end,
        "its last invoice is for another period",
    )?;
    ensure(line["amount"] == full_price, "another price was paid")?;
    let amount = invoice["amount_paid"].as_i64().ok_or("no amount")?;
    ensure(
        amount >= full_price && invoice["total"] == amount,
        "not paid in full",
    )?;
    ensure(
        invoice["pre_payment_credit_notes_amount"] == 0
            && invoice["post_payment_credit_notes_amount"] == 0,
        "it has a credit note",
    )?;

    let payment = only_one(&invoice["payments"]).ok_or("not exactly one payment")?;
    ensure(
        payment["status"] == "paid" && payment["amount_paid"] == amount,
        "the payment is not complete",
    )?;
    ensure(
        payment["payment"]["type"] == "payment_intent",
        "not paid through Stripe",
    )?;
    let intent = payment["payment"]["payment_intent"]
        .as_str()
        .ok_or("no payment intent")?;
    Ok((intent, amount))
}

/// Whether the money arrived, and nobody took it back or tries to.
fn payment_still_stands(payment: &serde_json::Value, amount: i64) -> Result<(), &'static str> {
    let charge = &payment["latest_charge"];
    if payment["status"] != "succeeded"
        || payment["amount_received"]
            .as_i64()
            .is_none_or(|received| received < amount)
        || charge["paid"] != true
        || charge["status"] != "succeeded"
    {
        return Err("the money has not arrived");
    }
    if charge["refunded"] != false || charge["amount_refunded"] != 0 {
        return Err("it was refunded");
    }
    if charge["disputed"] != false {
        return Err("it is disputed");
    }
    Ok(())
}

/// Cancel a Stripe subscription immediately, without a credit.
///
/// Used as the double-billing backstop: when a checkout supersedes an existing
/// subscription, the old one must not keep charging the customer.
async fn cancel_stripe_subscription(state: &AppState, subscription_id: &str) -> AppResult<()> {
    delete_stripe_subscription(state, subscription_id, "").await
}

/// End a subscription now, with the parameters in `query`. One that has already ended
/// is a success.
async fn delete_stripe_subscription(
    state: &AppState,
    subscription_id: &str,
    query: &str,
) -> AppResult<()> {
    let stripe_secret = state
        .stripe
        .secret_key
        .as_ref()
        .ok_or_else(|| AppError::Internal("Stripe is not configured".to_string()))?;

    // The shared client times out: a hung Stripe call must not hang the
    // request that triggered the cancel (an organization delete waits on it).
    let client = stripe_http_client()?;
    let url = stripe_api_url(&format!("/v1/subscriptions/{subscription_id}{query}"));

    let response = client
        .delete(url)
        .header("Authorization", format!("Bearer {}", stripe_secret))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to cancel subscription: {}", e)))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        // Already canceled and purged on Stripe's side: nothing left to stop.
        warn!(subscription_id = %subscription_id, "Stripe subscription not found while canceling");
        return Ok(());
    }
    if !response.status().is_success() {
        let status = response.status();
        let error_text = response.text().await.unwrap_or_default();
        // Stripe refuses to cancel a subscription that already ended. That is
        // the outcome we wanted; reporting it as a failure would retry the
        // cancel for as long as Stripe redelivers the event.
        if status.is_client_error()
            && stripe_subscription_has_ended(stripe_secret, subscription_id).await
        {
            warn!(subscription_id = %subscription_id, "Stripe subscription had already ended while canceling");
            return Ok(());
        }
        return Err(AppError::Internal(format!(
            "Stripe subscription cancel failed ({}): {}",
            status, error_text
        )));
    }

    info!(subscription_id = %subscription_id, "Canceled Stripe subscription");
    Ok(())
}

/// Whether Stripe reports the subscription as ended (canceled or expired).
/// Any failure to find out counts as "not ended".
async fn stripe_subscription_has_ended(stripe_secret: &str, subscription_id: &str) -> bool {
    let Ok(client) = stripe_http_client() else {
        return false;
    };
    let response = client
        .get(stripe_api_url(&format!(
            "/v1/subscriptions/{}",
            subscription_id
        )))
        .header("Authorization", format!("Bearer {}", stripe_secret))
        .send()
        .await;
    let Ok(response) = response else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let Ok(subscription) = response.json::<serde_json::Value>().await else {
        return false;
    };
    matches!(
        subscription["status"].as_str(),
        Some("canceled" | "incomplete_expired")
    )
}

/// Cancel the organization's Stripe subscriptions before the organization is
/// deleted.
///
/// Deleting an org used to leave its subscription running, so the customer
/// kept being charged for an organization that no longer existed. A checkout
/// that replaced a subscription records the old id in
/// `stripe_superseded_subscription_ids` (not on [`crate::models::Organization`]).
/// Canceling only the current id left that replaced subscription billing, and
/// the checkout webhook then ACKed because the row was already gone. Callers
/// must abort the delete when this returns an error.
///
/// Returns the subscriptions that were stopped, or None when there is no such
/// organization. A checkout can link another one while Stripe answers, so the
/// transaction that deletes compares them with the row under its lock
/// ([`crate::deletions::still_charged`]).
pub(crate) async fn cancel_subscription_before_org_delete(
    state: &AppState,
    org_id: &str,
) -> AppResult<Option<Vec<String>>> {
    let org: Option<StoredBilling> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{STORED_BILLING} WHERE id = $1"
    )))
    .bind(org_id)
    .fetch_optional(state.db.pool())
    .await?;
    let Some(org) = org else {
        return Ok(None);
    };

    let current = org.current_subscription();
    let mut to_cancel: Vec<String> = current.map(str::to_string).into_iter().collect();
    for id in &org.stripe_superseded_subscription_ids {
        if org.stripe_subscription_id.as_ref() != Some(id) {
            to_cancel.push(id.clone());
        }
    }

    if state.stripe.secret_key.is_some() {
        expire_open_checkouts(state, &org.id, None).await?;
    }
    if to_cancel.is_empty() {
        return Ok(Some(to_cancel));
    }
    if state.stripe.secret_key.is_none() {
        warn!(
            org_id = %org.id,
            subscriptions = ?to_cancel,
            "Organization has Stripe subscriptions but Stripe is not configured; not canceling them"
        );
        return Ok(Some(to_cancel));
    }

    // Every Stripe cancel first. A failure here leaves the row in place so the
    // caller can retry; the local status is updated only after all of them.
    for subscription_id in &to_cancel {
        cancel_stripe_subscription(state, subscription_id)
            .await
            .map_err(|e| {
                error!(org_id = %org.id, subscription_id = %subscription_id, error = %e,
                    "Could not cancel Stripe subscription before deleting organization");
                AppError::Conflict(
                    "The organization's subscription could not be canceled, so nothing was \
                     deleted. Try again, or cancel the subscription in the billing portal first."
                        .to_string(),
                )
            })?;
    }

    // Record the cancel locally only for a live current subscription: a
    // soft-deleted org no longer receives billing webhooks (its tombstone is
    // protected), so without this a later hard delete would try to cancel the
    // same subscription again. Superseded ids are not the current one.
    if let Some(current) = current {
        // Drop the id along with the status. Leaving it set made a later
        // plan-only admin update reconcile the canceled subscription and
        // overwrite the tier the operator just chose.
        sqlx::query(
            "UPDATE organizations SET stripe_subscription_id = NULL, \
             stripe_subscription_status = 'canceled', \
             stripe_cancel_at_period_end = FALSE, updated_at = NOW() \
             WHERE id = $1 AND stripe_subscription_id = $2",
        )
        .bind(&org.id)
        .bind(current)
        .execute(state.db.pool())
        .await?;
    }
    Ok(Some(to_cancel))
}

/// How often a delete starts over because a checkout was linked meanwhile.
pub(crate) const DELETE_ATTEMPTS: usize = 3;

/// Why an organization was not deleted: there is none, or its billing changed
/// each time.
pub(crate) async fn not_deleted(state: &AppState, org_id: &str) -> AppResult<AppError> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM organizations WHERE id = $1)")
            .bind(org_id)
            .fetch_one(state.db.pool())
            .await?;
    Ok(if exists {
        AppError::Conflict(
            "The organization's billing changed while it was being deleted, so nothing was \
             deleted. Please try again."
                .to_string(),
        )
    } else {
        AppError::NotFound(format!("Organization {org_id} not found"))
    })
}

/// Close the organization's checkout pages that can still be paid (Stripe keeps
/// a session open for up to 24 hours), but for the session `except`.
///
/// A page that cannot be closed stops nothing. If it is paid after a delete,
/// [`stop_checkout_without_organization`] ends that subscription.
async fn expire_open_checkouts(
    state: &AppState,
    org_id: &str,
    except: Option<&str>,
) -> AppResult<()> {
    let Some(stripe_secret) = state.stripe.secret_key.as_deref() else {
        return Ok(());
    };
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT session_id FROM stripe_checkout_sessions \
         WHERE organization_id = $1 AND created_at > NOW() - INTERVAL '25 hours' \
           AND session_id IS DISTINCT FROM $2 \
         ORDER BY created_at DESC LIMIT 20",
    )
    .bind(org_id)
    .bind(except)
    .fetch_all(state.db.pool())
    .await?;
    let client = stripe_http_client()?;
    let requests = sessions.iter().map(|session_id| {
        let request = client
            .post(stripe_api_url(&format!(
                "/v1/checkout/sessions/{session_id}/expire"
            )))
            .header("Authorization", format!("Bearer {stripe_secret}"))
            .send();
        async move {
            match request.await {
                // 4xx: paid or expired already, there is nothing to close.
                Ok(response) if !response.status().is_server_error() => {}
                Ok(response) => {
                    warn!(org_id = %org_id, session_id = %session_id, status = %response.status(),
                        "Could not close an open checkout page");
                }
                Err(e) => {
                    warn!(org_id = %org_id, session_id = %session_id, error = %e,
                        "Could not close an open checkout page");
                }
            }
        }
    });
    futures::future::join_all(requests).await;
    Ok(())
}

/// Drop an unpaid checkout's subscription when the delayed payment fails.
///
/// The purchase of an organization here is ended ([`end_unpaid_purchase`]). What
/// follows is for a subscription Stripe no longer knows, or no key to ask with.
///
/// `subscription.updated` (status=`incomplete`) can link the subscription
/// before the money arrives. Clear it only while that link is still the
/// incomplete subscription from this session, and leave `stripe_last_event_at`
/// alone: checkout timestamps are a different stream from subscription events.
async fn handle_async_payment_failed(state: &AppState, event: &StripeEvent) -> AppResult<()> {
    let session = &event.data.object;
    let Some(subscription_id) = non_empty_str(&session["subscription"]) else {
        info!(
            event_id = %event.id,
            "Checkout payment failed without a subscription; nothing to clear"
        );
        return Ok(());
    };
    if state.stripe.secret_key.is_some()
        && end_unpaid_purchase(state, event, subscription_id).await?
    {
        return Ok(());
    }

    let mut tx = state.db.pool().begin().await?;
    let cleared: Vec<StoredBilling> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{STORED_BILLING} WHERE stripe_subscription_id = $1 \
           AND stripe_subscription_status = 'incomplete' AND plan_tier <> 'deleted' \
         ORDER BY id FOR NO KEY UPDATE"
    )))
    .bind(subscription_id)
    .fetch_all(&mut *tx)
    .await?;
    for org in &cleared {
        // The plan stays: this subscription was never paid and gave none.
        sqlx::query(
            "UPDATE organizations \
             SET stripe_subscription_id = NULL, \
                 stripe_subscription_status = 'incomplete_expired', updated_at = NOW() \
             WHERE id = $1",
        )
        .bind(&org.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    for org in &cleared {
        invalidate_org_rate_limits(state.cache.as_ref(), &org.id).await;
    }

    if cleared.is_empty() {
        info!(
            event_id = %event.id,
            subscription_id = %subscription_id,
            "Checkout payment failed; no incomplete subscription to clear"
        );
    } else {
        warn!(
            event_id = %event.id,
            subscription_id = %subscription_id,
            "Checkout payment failed; cleared the unpaid subscription"
        );
    }
    Ok(())
}

/// End a subscription whose first payment, a bank debit, has failed.
///
/// The events of a customer who had a subscription before are applied before the
/// money arrives, so the organization can have the plan already, and it would keep
/// it as `past_due` for as long as Stripe tries again. An organization that is on
/// another subscription stays on that one.
///
/// Returns whether Stripe has settled the matter; false leaves it to the caller.
async fn end_unpaid_purchase(
    state: &AppState,
    event: &StripeEvent,
    subscription_id: &str,
) -> AppResult<bool> {
    let session = &event.data.object;
    // Other installs on the same Stripe account receive this event as well. Ours is
    // what an organization here is on, or what the customer of the organization that
    // the checkout names has bought.
    let ours: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM organizations WHERE plan_tier <> 'deleted' \
           AND (stripe_subscription_id = $1 OR (id = $2 AND stripe_customer_id = $3)))",
    )
    .bind(subscription_id)
    .bind(non_empty_str(
        &session["metadata"][CHECKOUT_ORG_METADATA_KEY],
    ))
    .bind(non_empty_str(&session["customer"]))
    .fetch_one(state.db.pool())
    .await?;
    if !ours {
        return Ok(false);
    }

    let latest_invoice = "?expand%5B%5D=latest_invoice";
    let Some(subscription) =
        fetch_subscription_with(state, subscription_id, latest_invoice).await?
    else {
        return Ok(false);
    };
    if !subscription_has_ended(subscription["status"].as_str().unwrap_or("")) {
        if !first_payment_is_missing(&subscription, session) {
            info!(event_id = %event.id, subscription_id = %subscription_id,
                "A checkout payment failed, but nothing is owed for it any more; not changing anything");
            return Ok(true);
        }
        // Before anything is written here: if it fails, the repeated event finds
        // everything as it was.
        cancel_stripe_subscription(state, subscription_id).await?;
        warn!(event_id = %event.id, subscription_id = %subscription_id,
            "The first payment of a subscription failed; canceled the subscription");
    }

    // An event from before the end can still be on its way, and must not bring the
    // plan back.
    let mut tx = state.db.pool().begin().await?;
    remember_ended_subscription(&mut tx, subscription_id).await?;
    tx.commit().await?;
    let orgs: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM organizations \
         WHERE stripe_subscription_id = $1 AND plan_tier <> 'deleted' ORDER BY id",
    )
    .bind(subscription_id)
    .fetch_all(state.db.pool())
    .await?;
    for org_id in &orgs {
        reconcile_org_from_subscription_id(state, org_id, subscription_id).await?;
    }
    Ok(true)
}

/// Whether the invoice of the checkout `session` is still to be paid. `subscription`
/// has its latest invoice in full.
///
/// The event can arrive days late, when the customer has paid in another way. So
/// Stripe's books decide, and anything unexpected in them speaks for the customer.
fn first_payment_is_missing(subscription: &serde_json::Value, session: &serde_json::Value) -> bool {
    let latest = &subscription["latest_invoice"];
    let same_invoice = match (
        non_empty_str(&session["invoice"]),
        non_empty_str(&latest["id"]),
    ) {
        (Some(first), Some(latest)) => first == latest,
        _ => true,
    };
    same_invoice && matches!(latest["status"].as_str(), Some("open" | "uncollectible"))
}

/// Handle subscription deleted event
async fn handle_subscription_deleted(state: &AppState, event: &StripeEvent) -> AppResult<()> {
    let subscription = &event.data.object;
    let Some(customer_id) = subscription["customer"].as_str() else {
        return Ok(());
    };
    let subscription_id = non_empty_str(&subscription["id"]);
    let event_time = event_created_at(event);

    let mut tx = state.db.pool().begin().await?;
    // Scoped to the org's *current* subscription id so a deletion event for a superseded
    // subscription (e.g. one we auto-canceled after a duplicate checkout) can never downgrade
    // an org that already moved to a newer subscription. A NULL id is matched for legacy rows
    // linked by customer only, unless the org's last subscription is known to have ended: a
    // late event of that one must not take away a plan an operator set since. The
    // stripe_last_event_at guard ignores stale re-deliveries.
    let orgs: Vec<StoredBilling> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{STORED_BILLING} WHERE stripe_customer_id = $1 AND plan_tier <> 'deleted' \
           AND (stripe_subscription_id = $2 \
                OR (stripe_subscription_id IS NULL \
                    AND COALESCE(stripe_subscription_status, '') \
                        NOT IN ('canceled', 'cancelled', 'incomplete_expired'))) \
           AND (stripe_last_event_at IS NULL OR stripe_last_event_at <= $3) \
         ORDER BY id FOR NO KEY UPDATE"
    )))
    .bind(customer_id)
    .bind(subscription_id)
    .bind(event_time)
    .fetch_all(&mut *tx)
    .await?;
    if let Some(subscription_id) = subscription_id {
        remember_ended_subscription(&mut tx, subscription_id).await?;
    }
    let ended_plan = determine_plan_tier(subscription, state);
    for org in &orgs {
        // A row without a subscription id is on this one only if it has the plan
        // that this one paid for. And an attempt that was never paid gave no plan.
        let another_plan = org.stripe_subscription_id.is_none()
            && ended_plan
                .as_ref()
                .is_some_and(|plan| *plan != org.plan_tier);
        let never_paid = org.never_paid(subscription_id.unwrap_or(""), "canceled");
        let paid = (!another_plan && !never_paid).then_some("free");
        let plan_tier = plan_after_stripe(&mut tx, org, paid).await?;
        sqlx::query(
            "UPDATE organizations \
             SET stripe_subscription_id = NULL, stripe_subscription_status = 'canceled', \
                 stripe_cancel_at_period_end = FALSE, plan_tier = $2, \
                 stripe_last_event_at = $3, updated_at = NOW() \
             WHERE id = $1",
        )
        .bind(&org.id)
        .bind(&plan_tier)
        .bind(event_time)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    // A cancellation is the sharpest case for stale limits: without this the
    // org keeps its paid rps/burst for up to the 60s cache TTL.
    for org in &orgs {
        invalidate_org_rate_limits(state.cache.as_ref(), &org.id).await;
    }

    // Stripe confirms the subscription is gone: if a checkout had replaced
    // it, there is nothing left to cancel.
    if let Some(subscription_id) = subscription_id {
        forget_superseded_subscription(state, subscription_id).await?;
    }

    info!(customer_id = %customer_id, subscription_id = ?subscription_id, organizations = orgs.len(), "Subscription ended");
    Ok(())
}

/// Extract the subscription id from an invoice object.
///
/// Stripe API "Basil" (2025-03-31+) moved the top-level `invoice.subscription`
/// field to `parent.subscription_details.subscription`; older API versions
/// still send the top-level field. Accept both so the recovery handler is not
/// a silent no-op on current API versions.
fn invoice_subscription_id(invoice: &serde_json::Value) -> Option<&str> {
    invoice["subscription"]
        .as_str()
        .or_else(|| invoice["parent"]["subscription_details"]["subscription"].as_str())
}

/// Whether any organization is linked to this Stripe customer.
async fn org_linked_to_customer(state: &AppState, customer_id: &str) -> AppResult<bool> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT id FROM organizations WHERE stripe_customer_id = $1 LIMIT 1")
            .bind(customer_id)
            .fetch_optional(state.db.pool())
            .await?;
    Ok(row.is_some())
}

/// Answer for an event whose customer is not linked to an organization yet.
///
/// Subscription and invoice events usually arrive before
/// checkout.session.completed links the customer. That is the normal path of
/// every new subscription, not a server fault, so it is answered 409 (Stripe
/// retries any non-2xx response) and logged at info, not as a 500 with an
/// error log.
fn retry_until_linked(event: &StripeEvent, customer_id: &str) -> AppError {
    info!(
        customer_id = %customer_id,
        event_id = %event.id,
        event_type = %event.event_type,
        "Stripe event arrived before its customer was linked to an organization; asking Stripe to retry"
    );
    AppError::Conflict(format!(
        "Stripe customer {} is not linked to an organization yet; retry later",
        customer_id
    ))
}

/// Whether an event for a not-yet-linked customer should be answered with a
/// retry request (see [`retry_until_linked`]). Linkage races
/// (subscription/invoice events arriving before
/// checkout.session.completed) resolve within minutes, and a checkout that is
/// linked later reads its subscription from Stripe. After an hour the customer is
/// one of another product on the same Stripe account, or orphaned (e.g. superseded
/// by a newer checkout), and retrying would only pollute webhook health.
fn should_request_retry_for_unlinked(event_time: DateTime<Utc>) -> bool {
    Utc::now() - event_time < chrono::Duration::hours(1)
}

/// Handle invoice.paid event
async fn handle_invoice_paid(state: &AppState, event: &StripeEvent) -> AppResult<()> {
    let invoice = &event.data.object;

    let customer_id = invoice["customer"].as_str();
    let subscription_id = invoice_subscription_id(invoice);

    if let (Some(customer_id), Some(subscription_id)) = (customer_id, subscription_id) {
        // Mark active without advancing stripe_last_event_at. Invoice timestamps share
        // a different stream than subscription.* events; bumping the shared clock here
        // used to drop a legitimate later plan-tier/subscription update that arrived
        // with an earlier Stripe `created` (out-of-order delivery).
        // Do not revive canceled subscriptions (subscription.deleted owns terminal state).
        // Match the invoice's subscription only: one customer can have a live
        // subscription and a replaced one, and a stale invoice must not overwrite
        // a newer subscription event (the clock is not advanced, so compare it).
        let event_time = event_created_at(event);
        let result = sqlx::query(
            r#"
            UPDATE organizations
            SET
                stripe_subscription_status = 'active',
                updated_at = NOW()
            WHERE stripe_customer_id = $1
              AND stripe_subscription_id = $2
              AND plan_tier <> 'deleted'
              AND COALESCE(stripe_subscription_status, '') NOT IN ('canceled', 'cancelled')
              AND (stripe_last_event_at IS NULL OR stripe_last_event_at <= $3)
            "#,
        )
        .bind(customer_id)
        .bind(subscription_id)
        .bind(event_time)
        .execute(state.db.pool())
        .await?;

        if result.rows_affected() == 0 {
            // No org linked yet (event raced ahead of checkout linkage): ask
            // Stripe to retry — a paying customer must not get stuck on the free tier
            // because a one-shot event was dropped. Already-canceled / orphaned
            // customers are ACKed instead.
            if !org_linked_to_customer(state, customer_id).await?
                && should_request_retry_for_unlinked(event_time)
            {
                return Err(retry_until_linked(event, customer_id));
            }
            info!(customer_id = %customer_id, event_id = %event.id, "Ignoring invoice.paid for unlinked, canceled, deleted, or a different subscription");
            return Ok(());
        }

        info!(customer_id = %customer_id, "Invoice paid, subscription active");
    }

    Ok(())
}

/// Handle invoice.payment_failed event
async fn handle_payment_failed(state: &AppState, event: &StripeEvent) -> AppResult<()> {
    let invoice = &event.data.object;

    let customer_id = invoice["customer"].as_str();

    // Only subscription-backed invoices may flip the org to past_due; a failed
    // one-off invoice must not degrade the subscription status (this also makes
    // the handler symmetric with invoice.paid).
    let Some(subscription_id) = invoice_subscription_id(invoice) else {
        info!(event_id = %event.id, "Ignoring invoice.payment_failed for non-subscription invoice");
        return Ok(());
    };

    if let Some(customer_id) = customer_id {
        // Invoice events do not move the clock. So a failure that arrives after the
        // customer has paid cannot be told from a new one, and Stripe is asked.
        if state.stripe.secret_key.is_some() {
            let orgs: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM organizations \
                 WHERE stripe_customer_id = $1 AND stripe_subscription_id = $2 \
                   AND plan_tier <> 'deleted' \
                   AND COALESCE(stripe_subscription_status, '') = 'active' \
                   AND (stripe_last_event_at IS NULL OR stripe_last_event_at <= $3) \
                 ORDER BY id",
            )
            .bind(customer_id)
            .bind(subscription_id)
            .bind(event_created_at(event))
            .fetch_all(state.db.pool())
            .await?;
            for org_id in &orgs {
                reconcile_org_from_subscription_id(state, org_id, subscription_id).await?;
            }
            if !orgs.is_empty() {
                warn!(customer_id = %customer_id, "Payment failed; read the subscription from Stripe");
                return Ok(());
            }
        }
        // Mark past_due without advancing stripe_last_event_at (see invoice.paid).
        // Only the invoice's own subscription, and only when this invoice is not
        // older than the last subscription event. A customer-wide update used to
        // mark every live org past_due, including one already on a newer sub.
        let event_time = event_created_at(event);
        let result = sqlx::query(
            r#"
            UPDATE organizations
            SET
                stripe_subscription_status = 'past_due',
                updated_at = NOW()
            WHERE stripe_customer_id = $1
              AND stripe_subscription_id = $2
              AND plan_tier <> 'deleted'
              -- A failed payment changes nothing about a subscription that was never
              -- paid (`incomplete`) or that Stripe has given up on (`unpaid`).
              AND COALESCE(stripe_subscription_status, '')
                  NOT IN ('canceled', 'cancelled', 'incomplete', 'unpaid')
              AND (stripe_last_event_at IS NULL OR stripe_last_event_at <= $3)
            "#,
        )
        .bind(customer_id)
        .bind(subscription_id)
        .bind(event_time)
        .execute(state.db.pool())
        .await?;

        if result.rows_affected() == 0 {
            // Same retry semantics as invoice.paid: not-linked-yet → 5xx for retry,
            // canceled/orphaned → ACK.
            if !org_linked_to_customer(state, customer_id).await?
                && should_request_retry_for_unlinked(event_time)
            {
                return Err(retry_until_linked(event, customer_id));
            }
            info!(customer_id = %customer_id, event_id = %event.id, "Ignoring invoice.payment_failed for unlinked, canceled, deleted, stale, or a different subscription");
            return Ok(());
        }

        warn!(customer_id = %customer_id, "Payment failed, subscription past_due");
    }

    Ok(())
}

/// Current period end of a subscription, in unix seconds.
///
/// Stripe API "Basil" (2025-03-31+) removed the top-level
/// `current_period_end`; it now lives on each subscription item. Accept both
/// so the column stops being stored as NULL on current API versions.
fn subscription_period_end(subscription: &serde_json::Value) -> Option<i64> {
    subscription["current_period_end"]
        .as_i64()
        .or_else(|| subscription["items"]["data"][0]["current_period_end"].as_i64())
}

/// Subscription statuses that must never carry a paid plan_tier.
///
/// Stripe emits both `customer.subscription.updated` (status → canceled) and
/// `customer.subscription.deleted` on cancel. The deleted handler sets
/// `plan_tier = free`; if an updated(canceled) with the same-or-later
/// `created` is applied afterward and we only map from price, that would
/// restore the paid tier. `unpaid` / `incomplete_expired` give no plan the
/// same way. `past_due`, `trialing`, and `active` keep the price-mapped tier
/// (grace and paid). `incomplete` is not terminal, but payment has not been
/// collected: [`resolve_plan_tier`] leaves the current tier unchanged.
fn is_terminal_subscription_status(status: &str) -> bool {
    subscription_has_ended(status) || status == "unpaid"
}

/// Statuses Stripe never changes again. `unpaid` is not one of them: the
/// customer can still pay the open invoice.
fn subscription_has_ended(status: &str) -> bool {
    matches!(status, "canceled" | "cancelled" | "incomplete_expired")
}

/// Resolve plan tier from subscription status + price.
///
/// Terminal statuses → `Some("free")`. `incomplete` → `None` (keep the current
/// tier; do not grant the price's plan before payment). Otherwise map from
/// the price id.
fn resolve_plan_tier(subscription: &serde_json::Value, state: &AppState) -> Option<String> {
    if let Some(status) = subscription["status"].as_str() {
        if is_terminal_subscription_status(status) {
            return Some("free".to_string());
        }
        // Not paid yet. Mapping the price granted the paid plan before checkout
        // succeeded. None keeps the current tier, so a canceled org stays free.
        if status == "incomplete" {
            return None;
        }
    }
    determine_plan_tier(subscription, state)
}

/// Determine plan tier from subscription prices (ignores status).
fn determine_plan_tier(subscription: &serde_json::Value, state: &AppState) -> Option<String> {
    let items = subscription["items"]["data"].as_array()?;
    let first_item = items.first()?;
    let price_id = first_item["price"]["id"].as_str()?;

    // Match against configured price IDs
    if let Some(ref starter_price) = state.stripe.starter_price_id {
        if price_id == starter_price {
            return Some("starter".to_string());
        }
    }
    if let Some(ref pro_price) = state.stripe.pro_price_id {
        if price_id == pro_price {
            return Some("pro".to_string());
        }
    }

    // Unknown price: the tier is intentionally kept (COALESCE), but silently
    // doing so hides entitlement drift — the customer is being charged a price
    // we can't map (rotated/annual/enterprise price id missing from env).
    error!(
        price_id = %price_id,
        subscription_id = ?subscription["id"].as_str(),
        "Stripe price id not mapped to any plan tier; keeping current tier — check STRIPE_*_PRICE_ID configuration"
    );
    None
}

/// Allowlist `return_url` for the Stripe billing portal.
///
/// Origin must be in `CORS_ALLOWED_ORIGINS` (same set the dashboard is served
/// from). Scheme must be https in production; http is only allowed for
/// localhost/127.0.0.1 outside production so local dashboards still work.
fn validate_portal_return_url(
    return_url: &str,
    allowed_origins: &[String],
    environment: Environment,
) -> AppResult<()> {
    let parsed = url::Url::parse(return_url)
        .map_err(|_| AppError::BadRequest("return_url must be a valid absolute URL".to_string()))?;

    let host = parsed.host_str().unwrap_or("");
    let is_loopback = host == "localhost" || host == "127.0.0.1" || host == "::1";

    match parsed.scheme() {
        "https" => {}
        "http" if environment != Environment::Production && is_loopback => {}
        "http" if environment == Environment::Production => {
            return Err(AppError::BadRequest(
                "return_url must use https in production".to_string(),
            ));
        }
        _ => {
            return Err(AppError::BadRequest(
                "return_url must use https (or http://localhost in non-production)".to_string(),
            ));
        }
    }

    // Rebuild origin without path/query/fragment. url::Url::origin() yields an
    // opaque Origin for some non-special schemes; for http(s) this is fine.
    let origin = {
        let mut origin = format!("{}://{}", parsed.scheme(), host);
        if let Some(port) = parsed.port() {
            // url::Url omits default ports from .port(); only non-default appear.
            origin.push(':');
            origin.push_str(&port.to_string());
        }
        origin
    };

    let allowed = allowed_origins.iter().any(|o| {
        // Compare case-insensitively on scheme/host; strip trailing slash if present.
        let normalized = o.trim().trim_end_matches('/');
        normalized.eq_ignore_ascii_case(&origin)
    });

    if !allowed {
        return Err(AppError::BadRequest(
            "return_url origin is not in the allowed list".to_string(),
        ));
    }

    Ok(())
}

/// Verify Stripe webhook signature
fn verify_stripe_signature(secret: &str, body: &[u8], signature: &str) -> AppResult<()> {
    // Parse Stripe signature format: t=timestamp,v1=signature
    // During webhook-secret rotation Stripe signs with both secrets and sends
    // MULTIPLE v1 entries — keep them all and accept any match, otherwise
    // webhooks are transiently lost for the whole rotation window.
    let mut timestamp = None;
    let mut v1_signatures: Vec<&str> = Vec::new();

    for part in signature.split(',') {
        if let Some((key, value)) = part.split_once('=') {
            match key {
                "t" => timestamp = Some(value),
                "v1" => v1_signatures.push(value),
                _ => {}
            }
        }
    }

    let timestamp_str = timestamp
        .ok_or_else(|| AppError::Authentication("Missing timestamp in signature".to_string()))?;
    if v1_signatures.is_empty() {
        return Err(AppError::Authentication("Missing v1 signature".to_string()));
    }

    // Validate timestamp
    let timestamp_secs: i64 = timestamp_str
        .parse()
        .map_err(|_| AppError::Authentication("Invalid timestamp format".to_string()))?;

    let now = Utc::now().timestamp();
    let age = now - timestamp_secs;

    if age > STRIPE_TIMESTAMP_TOLERANCE_SECS {
        return Err(AppError::Authentication(format!(
            "Webhook timestamp too old: {} seconds ago",
            age
        )));
    }
    if age < -60 {
        return Err(AppError::Authentication(
            "Webhook timestamp is in the future".to_string(),
        ));
    }

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| AppError::Internal("Invalid HMAC key".to_string()))?;

    // MAC over the RAW body bytes. The previous version built the signed payload
    // through `String::from_utf8_lossy`, which substitutes U+FFFD for any invalid
    // byte sequence — so the bytes fed to the HMAC were not guaranteed to be the
    // bytes Stripe signed. Stripe sends UTF-8 JSON so it never diverged in
    // practice, but a signature check must never transform its input.
    mac.update(timestamp_str.as_bytes());
    mac.update(b".");
    mac.update(body);

    let computed = hex::encode(mac.finalize().into_bytes());

    if !v1_signatures
        .iter()
        .any(|expected| constant_time_compare(&computed, expected))
    {
        return Err(AppError::Authentication(
            "Invalid webhook signature".to_string(),
        ));
    }

    Ok(())
}

/// Constant-time string comparison
fn constant_time_compare(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;

    let len_eq = a.len() == b.len();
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

    let bytes_eq = a_bytes.ct_eq(&b_bytes).into();
    len_eq && bytes_eq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_billing_status_response_serialization() {
        let response = BillingStatusResponse {
            plan_tier: "starter".to_string(),
            stripe_subscription_id: Some("sub_123".to_string()),
            stripe_subscription_status: Some("active".to_string()),
            stripe_current_period_end: Some(Utc::now()),
            stripe_cancel_at_period_end: Some(false),
            has_stripe_customer: true,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("starter"));
        assert!(json.contains("sub_123"));
        assert!(json.contains("active"));
        assert!(json.contains("has_stripe_customer"));
    }

    #[test]
    fn test_billing_status_response_without_subscription() {
        let response = BillingStatusResponse {
            plan_tier: "free".to_string(),
            stripe_subscription_id: None,
            stripe_subscription_status: None,
            stripe_current_period_end: None,
            stripe_cancel_at_period_end: None,
            has_stripe_customer: false,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("free"));
        assert!(json.contains("false")); // has_stripe_customer
    }

    #[test]
    fn test_create_portal_request_deserialization() {
        let json = r#"{"return_url": "https://example.com/billing"}"#;
        let request: CreatePortalRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.return_url, "https://example.com/billing");
    }

    #[test]
    fn test_create_portal_response_serialization() {
        let response = CreatePortalResponse {
            url: "https://billing.stripe.com/session/xxx".to_string(),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("https://billing.stripe.com/session/xxx"));
    }

    #[test]
    fn test_constant_time_compare() {
        assert!(constant_time_compare("abc", "abc"));
        assert!(!constant_time_compare("abc", "abd"));
        assert!(!constant_time_compare("abc", "abcd"));
        assert!(!constant_time_compare("", "a"));
        assert!(constant_time_compare("", ""));
    }

    #[test]
    fn test_stripe_event_deserialization() {
        let json = r#"{
            "id": "evt_123",
            "type": "customer.subscription.updated",
            "created": 1700000000,
            "data": {
                "object": {
                    "id": "sub_123",
                    "status": "active"
                }
            }
        }"#;

        let event: StripeEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.id, "evt_123");
        assert_eq!(event.event_type, "customer.subscription.updated");
        assert_eq!(event.created, 1700000000);
        assert_eq!(event.data.object["id"], "sub_123");
        assert_eq!(event.data.object["status"], "active");

        let created = event_created_at(&event);
        assert_eq!(created.timestamp(), 1700000000);
    }

    #[test]
    fn test_invoice_subscription_id_legacy_and_basil() {
        // Pre-Basil API versions: top-level subscription field.
        let legacy = serde_json::json!({ "subscription": "sub_legacy" });
        assert_eq!(invoice_subscription_id(&legacy), Some("sub_legacy"));

        // Basil (2025-03-31+): parent.subscription_details.subscription.
        let basil = serde_json::json!({
            "parent": { "subscription_details": { "subscription": "sub_basil" } }
        });
        assert_eq!(invoice_subscription_id(&basil), Some("sub_basil"));

        // One-off invoice: no subscription anywhere.
        let one_off = serde_json::json!({ "customer": "cus_1" });
        assert_eq!(invoice_subscription_id(&one_off), None);
    }

    #[test]
    fn test_stripe_event_without_created_treated_as_fresh() {
        let json = r#"{
            "id": "evt_456",
            "type": "invoice.paid",
            "data": { "object": {} }
        }"#;

        let event: StripeEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.created, 0);

        // Missing created must be treated as "now", never as stale.
        let before = Utc::now().timestamp() - 5;
        assert!(event_created_at(&event).timestamp() >= before);
    }

    fn sign_stripe_body(secret: &str, body: &[u8], ts: i64) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{}.{}", ts, String::from_utf8_lossy(body)).as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    #[test]
    fn test_stripe_signature_format() {
        // Test signature format parsing (not actual verification)
        let signature = "t=1700000000,v1=abc123def456";
        let parts: Vec<&str> = signature.split(',').collect();
        assert_eq!(parts.len(), 2);
        assert!(parts[0].starts_with("t="));
        assert!(parts[1].starts_with("v1="));
    }

    #[test]
    fn test_stripe_signature_accepts_valid_hmac() {
        let secret = "whsec_test_secret";
        let body = br#"{"id":"evt_ok","type":"invoice.paid","data":{"object":{}}}"#;
        let ts = Utc::now().timestamp();
        let v1 = sign_stripe_body(secret, body, ts);
        let header = format!("t={},v1={}", ts, v1);
        assert!(verify_stripe_signature(secret, body, &header).is_ok());
    }

    #[test]
    fn test_stripe_signature_rejects_tampered_body() {
        let secret = "whsec_test_secret";
        let body = br#"{"id":"evt_ok"}"#;
        let ts = Utc::now().timestamp();
        let v1 = sign_stripe_body(secret, body, ts);
        let header = format!("t={},v1={}", ts, v1);
        let tampered = br#"{"id":"evt_evil"}"#;
        assert!(verify_stripe_signature(secret, tampered, &header).is_err());
    }

    #[test]
    fn test_stripe_signature_rejects_stale_and_future_timestamp() {
        let secret = "whsec_test_secret";
        let body = b"{}";

        let stale_ts = Utc::now().timestamp() - STRIPE_TIMESTAMP_TOLERANCE_SECS - 1;
        let stale_v1 = sign_stripe_body(secret, body, stale_ts);
        let stale_header = format!("t={},v1={}", stale_ts, stale_v1);
        assert!(verify_stripe_signature(secret, body, &stale_header).is_err());

        let future_ts = Utc::now().timestamp() + 120;
        let future_v1 = sign_stripe_body(secret, body, future_ts);
        let future_header = format!("t={},v1={}", future_ts, future_v1);
        assert!(verify_stripe_signature(secret, body, &future_header).is_err());
    }

    #[test]
    fn test_stripe_signature_rejects_missing_parts() {
        let secret = "whsec_test_secret";
        let body = b"{}";
        let ts = Utc::now().timestamp();
        let v1 = sign_stripe_body(secret, body, ts);

        assert!(verify_stripe_signature(secret, body, &format!("v1={}", v1)).is_err());
        assert!(verify_stripe_signature(secret, body, &format!("t={}", ts)).is_err());
        assert!(verify_stripe_signature(secret, body, "").is_err());
    }

    #[test]
    fn test_stripe_signature_accepts_any_v1_during_rotation() {
        let secret = "whsec_test_secret";
        let body = b"{\"id\":\"evt_1\"}";
        let ts = Utc::now().timestamp();
        let valid = sign_stripe_body(secret, body, ts);

        // Valid signature first, stale one second (the rotation ordering that
        // used to fail because only the LAST v1 was kept).
        let header = format!("t={},v1={},v1={}", ts, valid, "0".repeat(64));
        assert!(verify_stripe_signature(secret, body, &header).is_ok());

        // And the reverse order still verifies.
        let header = format!("t={},v1={},v1={}", ts, "0".repeat(64), valid);
        assert!(verify_stripe_signature(secret, body, &header).is_ok());

        // No valid signature at all fails.
        let header = format!("t={},v1={}", ts, "0".repeat(64));
        assert!(verify_stripe_signature(secret, body, &header).is_err());
    }

    fn stored(subscription: Option<&str>, status: &str, last: Option<i64>) -> StoredBilling {
        StoredBilling {
            id: "org".to_string(),
            plan_tier: "starter".to_string(),
            stripe_subscription_id: subscription.map(str::to_string),
            stripe_subscription_status: Some(status.to_string()),
            stripe_current_period_end: None,
            stripe_cancel_at_period_end: None,
            stripe_last_event_at: last.map(at),
            stripe_superseded_subscription_ids: Vec::new(),
        }
    }

    fn incoming(id: &str, status: &str, plan: Option<&str>) -> SubscriptionState {
        SubscriptionState {
            id: id.to_string(),
            status: status.to_string(),
            current_period_end: None,
            cancel_at_period_end: Some(false),
            plan_tier: plan.map(str::to_string),
        }
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    #[test]
    fn subscription_events_end_alike_in_any_order() {
        use EventDecision::{Apply, Ignore, ReadAgain};
        let active = stored(Some("sub_a"), "active", Some(100));
        let past_due = incoming("sub_a", "past_due", Some("starter"));
        let decide = |org: &StoredBilling, event: &SubscriptionState, ended, time| {
            decide_subscription_event(org, &org.plan_tier, event, ended, at(time))
        };

        assert_eq!(decide(&active, &past_due, false, 101), Apply);
        assert_eq!(decide(&active, &past_due, false, 99), Ignore);
        assert_eq!(decide(&active, &past_due, false, 100), ReadAgain);
        // The same second, but nothing new in it.
        let same = incoming("sub_a", "active", Some("starter"));
        assert_eq!(decide(&active, &same, false, 100), Apply);
        // An end is final, whatever else happened in that second.
        let canceled = incoming("sub_a", "canceled", Some("free"));
        assert_eq!(decide(&active, &canceled, true, 100), Apply);
        // A paid subscription never becomes `incomplete` again.
        let incomplete = incoming("sub_a", "incomplete", None);
        assert_eq!(decide(&active, &incomplete, false, 101), Ignore);

        // No subscription: a new one attaches, an ended or terminal one does not.
        let none = stored(None, "canceled", Some(100));
        assert_eq!(decide(&none, &past_due, false, 101), Apply);
        assert_eq!(decide(&none, &past_due, false, 100), ReadAgain);
        assert_eq!(decide(&none, &past_due, true, 101), Ignore);
        assert_eq!(decide(&none, &canceled, true, 101), Ignore);

        // Another subscription of the same customer never takes over, not even
        // from one that is unpaid.
        let other = incoming("sub_b", "active", Some("pro"));
        assert_eq!(decide(&active, &other, false, 101), Ignore);
        let unpaid = stored(Some("sub_a"), "unpaid", Some(100));
        assert_eq!(decide(&unpaid, &other, false, 101), Ignore);
    }

    #[test]
    fn test_subscription_period_end_basil_and_legacy() {
        let legacy = serde_json::json!({ "current_period_end": 1700000000 });
        assert_eq!(subscription_period_end(&legacy), Some(1700000000));

        let basil = serde_json::json!({
            "items": { "data": [ { "current_period_end": 1800000000 } ] }
        });
        assert_eq!(subscription_period_end(&basil), Some(1800000000));

        let none = serde_json::json!({});
        assert_eq!(subscription_period_end(&none), None);
    }

    #[test]
    fn test_stripe_timestamp_tolerance() {
        assert_eq!(STRIPE_TIMESTAMP_TOLERANCE_SECS, 300);
    }

    #[test]
    fn test_terminal_subscription_status_forces_free() {
        assert!(is_terminal_subscription_status("canceled"));
        assert!(is_terminal_subscription_status("unpaid"));
        assert!(is_terminal_subscription_status("incomplete_expired"));
        // Grace / in-progress — must NOT force free (price mapping applies).
        assert!(!is_terminal_subscription_status("active"));
        assert!(!is_terminal_subscription_status("past_due"));
        assert!(!is_terminal_subscription_status("trialing"));
        assert!(!is_terminal_subscription_status("incomplete"));
    }

    #[test]
    fn test_resolve_plan_tier_canceled_ignores_price() {
        // Minimal AppState-shaped stripe config isn't needed: terminal status
        // short-circuits before price lookup. Build a canceled sub with a
        // price that would otherwise map if we only looked at price ids.
        let canceled = serde_json::json!({
            "id": "sub_x",
            "status": "canceled",
            "items": { "data": [{ "price": { "id": "price_pro" } }] }
        });
        // resolve_plan_tier needs AppState — test the status gate directly and
        // the free-forcing branch via a thin wrapper on the pure helper.
        assert!(is_terminal_subscription_status(
            canceled["status"].as_str().unwrap()
        ));
        // Simulate resolve_plan_tier's terminal branch:
        let tier = if is_terminal_subscription_status(canceled["status"].as_str().unwrap()) {
            Some("free".to_string())
        } else {
            None
        };
        assert_eq!(tier.as_deref(), Some("free"));
    }

    #[test]
    fn test_parse_checkout_plan_accepts_only_starter_and_pro() {
        assert_eq!(
            parse_checkout_plan(br#"{"plan":"starter"}"#).unwrap(),
            "starter"
        );
        assert_eq!(parse_checkout_plan(br#"{"plan":"pro"}"#).unwrap(), "pro");
        for body in [
            &br#"{"plan":"enterprise"}"#[..],
            br#"{"plan":"free"}"#,
            br#"{"plan":"PRO"}"#,
            br#"{"plan":7}"#,
            br#"{}"#,
            b"",
            b"not json",
        ] {
            assert!(
                matches!(parse_checkout_plan(body), Err(AppError::Validation(_))),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn test_checkout_session_form_binds_the_org() {
        let form = checkout_session_form(
            "org-1",
            "price_pro",
            None,
            Some("owner@example.com"),
            "https://spooled.cloud",
        );
        let get = |key: &str| form.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("mode"), Some("subscription"));
        assert_eq!(get("line_items[0][price]"), Some("price_pro"));
        assert_eq!(get("client_reference_id"), Some("org-1"));
        assert_eq!(get("metadata[spooled_org_id]"), Some("org-1"));
        assert_eq!(
            get("subscription_data[metadata][spooled_org_id]"),
            Some("org-1")
        );
        assert_eq!(
            get("success_url"),
            Some("https://spooled.cloud/account/billing?checkout=success")
        );
        assert_eq!(
            get("cancel_url"),
            Some("https://spooled.cloud/account/billing?checkout=cancel")
        );
        assert_eq!(get("customer_email"), Some("owner@example.com"));
        assert_eq!(get("customer"), None);

        // An existing customer is reused instead of prefilling an email.
        let form = checkout_session_form(
            "org-1",
            "price_pro",
            Some("cus_1"),
            Some("owner@example.com"),
            "https://spooled.cloud",
        );
        assert!(form.iter().any(|(k, v)| k == "customer" && v == "cus_1"));
        assert!(!form.iter().any(|(k, _)| k == "customer_email"));
    }

    #[test]
    fn test_checkout_price_id_ignores_blank_and_unknown_plans() {
        let stripe = StripeSettings {
            secret_key: None,
            webhook_secret: None,
            starter_price_id: Some("price_starter".to_string()),
            pro_price_id: Some("  ".to_string()),
            billing_portal_config_id: None,
        };
        assert_eq!(checkout_price_id(&stripe, "starter"), Some("price_starter"));
        assert_eq!(checkout_price_id(&stripe, "pro"), None);
        assert_eq!(checkout_price_id(&stripe, "enterprise"), None);
    }

    #[tokio::test]
    async fn test_stripe_api_url_override_is_scoped_to_the_task() {
        assert_eq!(
            stripe_api_url("/v1/subscriptions/sub_1"),
            "https://api.stripe.com/v1/subscriptions/sub_1"
        );
        let inside = with_stripe_api_base("http://127.0.0.1:9/".to_string(), async {
            stripe_api_url("/v1/subscriptions/sub_1")
        })
        .await;
        assert_eq!(inside, "http://127.0.0.1:9/v1/subscriptions/sub_1");
        assert!(stripe_api_url("/x").starts_with("https://api.stripe.com"));
    }

    #[test]
    fn test_portal_return_url_allowlist() {
        let allowed = vec![
            "https://dashboard.spooled.cloud".to_string(),
            "https://spooled.cloud".to_string(),
        ];

        assert!(validate_portal_return_url(
            "https://dashboard.spooled.cloud/settings/billing",
            &allowed,
            Environment::Production,
        )
        .is_ok());

        assert!(validate_portal_return_url(
            "https://evil.example/phish",
            &allowed,
            Environment::Production,
        )
        .is_err());

        assert!(validate_portal_return_url(
            "http://dashboard.spooled.cloud/billing",
            &allowed,
            Environment::Production,
        )
        .is_err());

        // Localhost http OK outside production when allowlisted.
        let local = vec!["http://localhost:4321".to_string()];
        assert!(validate_portal_return_url(
            "http://localhost:4321/account/billing",
            &local,
            Environment::Development,
        )
        .is_ok());
        assert!(validate_portal_return_url(
            "http://localhost:4321/account/billing",
            &local,
            Environment::Production,
        )
        .is_err());

        assert!(
            validate_portal_return_url("not-a-url", &allowed, Environment::Production,).is_err()
        );
    }
}
