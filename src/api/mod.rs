//! API module for Spooled Backend
//!
//! This module contains all HTTP handlers, middleware, and routing.

pub mod handlers;
pub mod middleware;
pub mod pagination;
pub mod serve;

// Cursor pagination exports for API consumers
#[allow(unused_imports)]
pub use pagination::{Cursor, CursorItem, CursorPage, CursorQuery};

use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::DefaultBodyLimit,
    routing::{delete, get, post, put},
    Router,
};
use tower::ServiceBuilder;
use tower_http::{
    compression::CompressionLayer,
    cors::{Any, CorsLayer},
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

use crate::announce::Announcer;
use crate::cache::RedisCache;
use crate::config::Settings;
use crate::db::Database;
use crate::observability::Metrics;
use crate::outgoing_webhooks::service::OutgoingWebhookService;
use crate::shutdown::Shutdown;

use self::middleware::api_versioning_middleware;

/// Application state shared across handlers
#[derive(Clone)]
pub struct AppState {
    pub db: Database,
    pub cache: Option<RedisCache>,
    pub metrics: Arc<Metrics>,
    pub settings: Settings,
    /// Stripe configuration (extracted for easy access)
    pub stripe: crate::config::StripeSettings,
    /// Process start time, for reporting server uptime (e.g. /admin/stats).
    pub start_time: std::time::Instant,
    /// Org-level outgoing webhook dispatcher (job/queue/worker/schedule events).
    pub outgoing_webhooks: Arc<OutgoingWebhookService>,
    /// Ends the realtime streams when the server stops.
    pub shutdown: Shutdown,
}

impl AppState {
    pub fn new(
        db: Database,
        cache: Option<RedisCache>,
        metrics: Metrics,
        settings: Settings,
    ) -> Self {
        let stripe = settings.stripe.clone();
        // Webhook URL checks (completion webhooks, outgoing webhooks, the
        // connect-time resolver) follow the configured environment: anything
        // but Development requires HTTPS and refuses loopback (API-4).
        crate::security::set_url_policy_environment(&settings.server.environment);
        // Sample pool usage on every scrape (spooled_database_connections_*).
        metrics.attach_pool(db.pool().clone());
        let outgoing_webhooks = Arc::new(OutgoingWebhookService::new(
            db.pool().clone(),
            settings.outgoing_webhooks.max_attempts,
            settings.outgoing_webhooks.max_concurrent_deliveries,
        ));
        outgoing_webhooks.send_notices_with(settings.email.clone());
        // And its delivery counters (spooled_outgoing_webhook_*,
        // spooled_completion_webhooks_dropped_total).
        metrics.attach_outgoing_webhooks(Arc::clone(&outgoing_webhooks));
        Self {
            db,
            cache,
            metrics: Arc::new(metrics),
            settings,
            stripe,
            start_time: std::time::Instant::now(),
            outgoing_webhooks,
            shutdown: Shutdown::default(),
        }
    }

    /// Sends the events of jobs and workers.
    pub fn announcer(&self) -> Announcer {
        Announcer::new(self.cache.clone(), Arc::clone(&self.outgoing_webhooks))
    }
}

/// Response headers exposed to cross-origin callers (rate limit state, retry
/// hint, request id, list pagination hint).
pub(crate) fn cors_exposed_headers() -> Vec<axum::http::header::HeaderName> {
    [
        "x-ratelimit-limit",
        "x-ratelimit-remaining",
        "x-ratelimit-reset",
        "x-ratelimit-scope",
        "retry-after",
        "x-request-id",
        "x-has-more",
        "x-api-version",
    ]
    .into_iter()
    .map(axum::http::header::HeaderName::from_static)
    .collect()
}

/// Build the main application router
pub fn router(state: AppState) -> Router {
    let routes = Router::new()
        // Health endpoints (public - no auth required)
        .route("/health", get(handlers::health::health_check))
        .route("/health/live", get(handlers::health::liveness))
        .route("/health/ready", get(handlers::health::readiness))
        // Dashboard endpoint moved to /api/v1 to require authentication
        // Previously was at /health/dashboard without auth middleware, causing runtime errors
        // Metrics endpoint (Prometheus format)
        .route("/metrics", get(handlers::metrics::prometheus_metrics))
        // API v1 with versioning middleware
        .nest(
            "/api/v1",
            api_v1_router(state.clone())
                .layer(axum::middleware::from_fn(api_versioning_middleware)),
        )
        .fallback(middleware::error_body::route_not_found)
        .method_not_allowed_fallback(middleware::error_body::method_not_allowed);
    with_middleware(routes, &state, REQUEST_TIMEOUT).with_state(state)
}

/// Upper bound for the start of an answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What applies to every request, whether a route matches it or not.
///
/// CORS is configurable based on environment
/// - Development: Allow any origin (for local testing)
/// - Production: Restrict to configured origins only
fn with_middleware(
    routes: Router<AppState>,
    state: &AppState,
    timeout: Duration,
) -> Router<AppState> {
    use crate::config::Environment;

    // Response headers a cross-origin dashboard must be able to read.
    let exposed_headers = cors_exposed_headers();

    // Only allow Any origin in development
    // In production, CORS should be restricted to prevent CSRF attacks
    let cors = if state.settings.server.environment == Environment::Production {
        // In production, only the configured origins are allowed. Reflecting the
        // request origin (mirror_request) is equivalent to Any for browsers and
        // defeats CORS entirely.
        let allowed_origins: Vec<axum::http::HeaderValue> = state
            .settings
            .server
            .cors_allowed_origins
            .iter()
            .filter_map(|origin| match origin.parse() {
                Ok(v) => Some(v),
                Err(_) => {
                    tracing::warn!(origin = %origin, "Ignoring invalid CORS origin");
                    None
                }
            })
            .collect();
        tracing::info!(
            origins = ?state.settings.server.cors_allowed_origins,
            "Production mode: CORS restricted to configured origins"
        );
        CorsLayer::new()
            .allow_origin(tower_http::cors::AllowOrigin::list(allowed_origins))
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::PATCH,
                axum::http::Method::DELETE,
                axum::http::Method::OPTIONS,
            ])
            .allow_headers([
                axum::http::header::AUTHORIZATION,
                axum::http::header::CONTENT_TYPE,
                axum::http::header::HeaderName::from_static("x-api-key"),
                axum::http::header::HeaderName::from_static("x-request-id"),
                axum::http::header::HeaderName::from_static("x-admin-key"),
                axum::http::header::HeaderName::from_static("x-organization-id"),
                axum::http::header::HeaderName::from_static("x-api-version"),
            ])
            .expose_headers(exposed_headers.clone())
    } else {
        // Development mode: allow any origin for easier testing
        tracing::info!("Development mode: Using permissive CORS policy");
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any)
            .expose_headers(exposed_headers)
    };

    #[allow(deprecated)] // TimeoutLayer::new is deprecated but with_status_code is not yet stable
    let timeout_layer = TimeoutLayer::new(timeout);

    let middleware = ServiceBuilder::new()
        // Outermost, so the duration covers every other layer (timeout included).
        .layer(axum::middleware::from_fn_with_state(
            state.metrics.clone(),
            crate::observability::track_http_metrics,
        ))
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http())
        .layer(CompressionLayer::new())
        // On every answer, whoever gives it: clients tell the API by it from a
        // proxy that answers in its place.
        .layer(axum::middleware::from_fn(middleware::mark_api_answer))
        .layer(cors)
        // Security headers (X-Frame-Options, nosniff, Referrer-Policy, CSP,
        // Permissions-Policy, HSTS when ENABLE_HSTS=true). The middleware
        // existed but was never mounted, so the API served none of them.
        .layer(axum::middleware::from_fn(
            middleware::security_headers_middleware,
        ))
        // Give every 4xx/5xx the standard `{code, message}` JSON body before
        // compression sees it (extractor rejections, plain-text handler errors
        // and empty router 404/405s were not JSON).
        .layer(axum::middleware::from_fn(
            middleware::error_body::normalize_error_body,
        ))
        // Innermost, so that its 408 gets the CORS headers and the JSON body too:
        // a browser reported a slow call as a CORS error.
        .layer(timeout_layer);

    routes.layer(middleware)
}

/// Jobs accepted by one `/jobs/bulk` request (see `BulkEnqueueRequest`).
const BULK_MAX_JOBS: usize = 100;
/// JSON envelope allowance per bulk item (priority, idempotency key, schedule...).
const BULK_ITEM_OVERHEAD_BYTES: usize = 4 * 1024;
/// Hard ceiling for a `/jobs/bulk` or `/workflows` body. 100 jobs at a 1 MiB payload cap would
/// be ~100 MiB buffered per request, so the cap stays at 32 MiB; a batch that
/// needs more is split by the client. Every other route keeps axum's 2 MiB default.
const BULK_BODY_LIMIT_CEILING: usize = 32 * 1024 * 1024;

/// Body limit for `/jobs/bulk`: 100 jobs at the largest plan payload cap plus
/// envelope overhead, never below axum's 2 MiB default and never above the ceiling.
fn bulk_body_limit() -> usize {
    let largest_payload = crate::config::PlanLimits::all_tiers()
        .iter()
        .map(|plan| plan.max_payload_size_bytes)
        .max()
        .unwrap_or(0);
    bulk_body_limit_for(largest_payload)
}

fn bulk_body_limit_for(largest_payload: usize) -> usize {
    const AXUM_DEFAULT: usize = 2 * 1024 * 1024;
    BULK_MAX_JOBS
        .saturating_mul(largest_payload.saturating_add(BULK_ITEM_OVERHEAD_BYTES))
        .clamp(AXUM_DEFAULT, BULK_BODY_LIMIT_CEILING)
}

/// API v1 routes - split into public and protected
fn api_v1_router(state: AppState) -> Router<AppState> {
    // Public routes (no authentication required)
    let public_routes = Router::new()
        .route("/auth/login", post(handlers::auth::login))
        .route("/auth/refresh", post(handlers::auth::refresh_token))
        .route("/auth/validate", post(handlers::auth::validate_token))
        // Email login flow (passwordless)
        .route("/auth/email/start", post(handlers::email_login::start))
        .route("/auth/email/verify", post(handlers::email_login::verify))
        .route("/auth/check-email", get(handlers::email_login::check_email))
        .route(
            "/auth/signup/complete",
            post(handlers::email_login::complete_signup),
        )
        // Webhooks are authenticated via signatures, not API keys
        .route(
            "/webhooks/{org_id}/custom",
            post(handlers::webhooks::custom),
        )
        // Stripe billing webhook (separate from job webhooks)
        .route("/billing/webhook", post(handlers::billing::webhook))
        // Organization creation is public (for onboarding)
        .route("/organizations", post(handlers::organizations::create))
        // Slug helpers are public — used during signup before an account exists
        .route(
            "/organizations/check-slug",
            get(handlers::organizations::check_slug),
        )
        .route(
            "/organizations/generate-slug",
            post(handlers::organizations::generate_slug),
        )
        // Auth/me uses JWT validation internally (not API key middleware)
        .route("/auth/me", get(handlers::auth::me))
        // Global rate limiting for public endpoints (protects auth/webhooks/signup).
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::plan_rate_limit::plan_rate_limit_middleware,
        ));

    // Protected routes (require API key authentication)
    // Auth middleware is applied via route_layer which runs AFTER state extraction
    let protected_routes = Router::new()
        // Auth endpoints that need context
        .route("/auth/logout", post(handlers::auth::logout))
        // Dashboard
        .route("/dashboard", get(handlers::health::dashboard_data))
        // Organizations (except create/check-slug/generate-slug which are public)
        .route("/organizations", get(handlers::organizations::list))
        .route("/organizations/usage", get(handlers::organizations::usage))
        .route("/organizations/{id}", get(handlers::organizations::get))
        .route("/organizations/{id}", put(handlers::organizations::update))
        .route(
            "/organizations/{id}/members",
            get(handlers::organizations::members),
        )
        .route(
            "/organizations/{id}",
            delete(handlers::organizations::delete),
        )
        // Billing email confirmation (email login only trusts verified addresses)
        .route(
            "/organizations/billing-email/verification",
            post(handlers::email_login::start_billing_email_verification),
        )
        .route(
            "/organizations/billing-email/verify",
            post(handlers::email_login::verify_billing_email),
        )
        // Organization webhook token management
        .route(
            "/organizations/webhook-token",
            get(handlers::organizations::get_webhook_token),
        )
        .route(
            "/organizations/webhook-token/regenerate",
            post(handlers::organizations::regenerate_webhook_token),
        )
        .route(
            "/organizations/webhook-token/clear",
            post(handlers::organizations::clear_webhook_token),
        )
        // Jobs - CRUD
        .route("/jobs", get(handlers::jobs::list))
        .route("/jobs", post(handlers::jobs::create))
        .route("/jobs/stats", get(handlers::jobs::stats))
        .route("/jobs/status", get(handlers::jobs::batch_status))
        .route(
            "/jobs/bulk",
            post(handlers::jobs::bulk_enqueue).layer(DefaultBodyLimit::max(bulk_body_limit())),
        )
        .route("/jobs/claim", post(handlers::jobs::claim))
        .route("/jobs/{id}", get(handlers::jobs::get))
        .route("/jobs/{id}", delete(handlers::jobs::cancel))
        .route("/jobs/{id}/retry", post(handlers::jobs::retry))
        .route("/jobs/{id}/priority", put(handlers::jobs::boost_priority))
        .route("/jobs/{id}/complete", post(handlers::jobs::complete))
        .route("/jobs/{id}/fail", post(handlers::jobs::fail))
        .route("/jobs/{id}/heartbeat", post(handlers::jobs::heartbeat))
        .route("/jobs/{id}/release", post(handlers::jobs::release))
        .route("/jobs/{id}/history", get(handlers::jobs::history))
        // Dead Letter Queue Management
        .route("/jobs/dlq", get(handlers::jobs::list_dlq))
        .route("/jobs/dlq/retry", post(handlers::jobs::retry_dlq))
        .route("/jobs/dlq/purge", post(handlers::jobs::purge_dlq))
        // Queues - Config and Control
        .route("/queues", get(handlers::queues::list))
        .route("/queues/{name}", get(handlers::queues::get))
        .route("/queues/{name}", delete(handlers::queues::delete))
        .route(
            "/queues/{name}/config",
            put(handlers::queues::update_config),
        )
        .route("/queues/{name}/stats", get(handlers::queues::stats))
        .route("/queues/{name}/pause", post(handlers::queues::pause))
        .route("/queues/{name}/resume", post(handlers::queues::resume))
        // Workers
        .route("/workers", get(handlers::workers::list))
        .route("/workers/register", post(handlers::workers::register))
        .route("/workers/{id}", get(handlers::workers::get))
        .route(
            "/workers/{id}/heartbeat",
            post(handlers::workers::heartbeat),
        )
        .route(
            "/workers/{id}/deregister",
            post(handlers::workers::deregister),
        )
        // API Keys
        .route("/api-keys", get(handlers::api_keys::list))
        .route("/api-keys", post(handlers::api_keys::create))
        .route("/api-keys/{id}", get(handlers::api_keys::get))
        .route("/api-keys/{id}", put(handlers::api_keys::update))
        .route("/api-keys/{id}", delete(handlers::api_keys::revoke))
        // Workflows
        .route("/workflows", get(handlers::workflows::list))
        // A workflow carries many job payloads in one request, as a bulk enqueue does.
        .route(
            "/workflows",
            post(handlers::workflows::create).layer(DefaultBodyLimit::max(bulk_body_limit())),
        )
        .route("/workflows/{id}", get(handlers::workflows::get))
        .route("/workflows/{id}/cancel", post(handlers::workflows::cancel))
        .route("/workflows/{id}/retry", post(handlers::workflows::retry))
        // Job dependencies
        .route(
            "/jobs/{id}/dependencies",
            get(handlers::workflows::get_job_dependencies),
        )
        .route(
            "/jobs/{id}/dependencies",
            post(handlers::workflows::add_dependencies),
        )
        // Schedules (cron jobs)
        .route("/schedules", get(handlers::schedules::list))
        .route("/schedules", post(handlers::schedules::create))
        .route("/schedules/{id}", get(handlers::schedules::get))
        .route("/schedules/{id}", put(handlers::schedules::update))
        .route("/schedules/{id}", delete(handlers::schedules::delete))
        .route("/schedules/{id}/pause", post(handlers::schedules::pause))
        .route("/schedules/{id}/resume", post(handlers::schedules::resume))
        .route(
            "/schedules/{id}/trigger",
            post(handlers::schedules::trigger),
        )
        .route("/schedules/{id}/history", get(handlers::schedules::history))
        // Inbound webhook request log
        .route(
            "/webhooks/deliveries",
            get(handlers::webhooks::list_deliveries),
        )
        // Outgoing Webhooks (notification configuration)
        .route("/outgoing-webhooks", get(handlers::outgoing_webhooks::list))
        .route(
            "/outgoing-webhooks",
            post(handlers::outgoing_webhooks::create),
        )
        .route(
            "/outgoing-webhooks/{id}",
            get(handlers::outgoing_webhooks::get),
        )
        .route(
            "/outgoing-webhooks/{id}",
            put(handlers::outgoing_webhooks::update),
        )
        .route(
            "/outgoing-webhooks/{id}",
            delete(handlers::outgoing_webhooks::delete),
        )
        .route(
            "/outgoing-webhooks/{id}/test",
            post(handlers::outgoing_webhooks::test),
        )
        .route(
            "/outgoing-webhooks/{id}/deliveries",
            get(handlers::outgoing_webhooks::deliveries),
        )
        .route(
            "/outgoing-webhooks/{id}/retry/{delivery_id}",
            post(handlers::outgoing_webhooks::retry_delivery),
        )
        // Billing endpoints
        .route("/billing/status", get(handlers::billing::status))
        .route("/billing/portal", post(handlers::billing::create_portal))
        .route(
            "/billing/checkout",
            post(handlers::billing::create_checkout),
        )
        // Apply authentication middleware to all protected routes
        // route_layer runs the middleware for matched routes only
        // IMPORTANT: auth must run BEFORE plan-based rate limiting so the limiter can use ApiKeyContext.
        // In tower layering, the LAST route_layer is the OUTERMOST layer.
        // So we attach rate limiting first, then auth.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::plan_rate_limit::plan_rate_limit_middleware,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::auth::authenticate_api_key,
        ));

    // Realtime endpoints are the ONLY routes that may carry the credential in
    // the query string: browser `EventSource`/`WebSocket` cannot set an
    // `Authorization` header. Everything else is header-only, so long-lived API
    // keys stop appearing in proxy access logs, CDN logs and tracing spans.
    //
    // NOTE: the Go SDK's SSE client sends `?api_key=` with no header
    // (spooled-sdk-go realtime/sse.go), and the dashboard's EventSource/WebSocket
    // send `?token=<jwt>` — both keep working through this router.
    let realtime_routes = Router::new()
        .route("/ws", get(handlers::realtime::websocket_handler))
        .route("/events", get(handlers::realtime::sse_events_handler))
        .route(
            "/events/jobs/{id}",
            get(handlers::realtime::sse_job_handler),
        )
        .route(
            "/events/queues/{name}",
            get(handlers::realtime::sse_queue_handler),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::plan_rate_limit::plan_rate_limit_middleware,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::auth::authenticate_api_key_allow_query,
        ));

    // Admin routes (require X-Admin-Key authentication)
    // Layer order: last added runs first → rate limit, then admin auth.
    let admin_routes = Router::new()
        .route(
            "/admin/organizations",
            get(handlers::admin::list_organizations).post(handlers::admin::create_organization),
        )
        .route(
            "/admin/organizations/{id}",
            get(handlers::admin::get_organization),
        )
        .route(
            "/admin/organizations/{id}",
            axum::routing::patch(handlers::admin::update_organization),
        )
        .route(
            "/admin/organizations/{id}",
            delete(handlers::admin::delete_organization),
        )
        .route(
            "/admin/organizations/{id}/api-keys",
            axum::routing::post(handlers::admin::create_api_key),
        )
        .route(
            "/admin/organizations/{id}/reset-usage",
            axum::routing::post(handlers::admin::reset_usage),
        )
        .route("/admin/stats", get(handlers::admin::get_platform_stats))
        .route("/admin/plans", get(handlers::admin::list_plans))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::admin_auth::require_admin,
        ))
        .route_layer(axum::middleware::from_fn_with_state(
            state,
            middleware::plan_rate_limit::admin_rate_limit_middleware,
        ));

    // Merge public, protected, realtime, and admin routes
    public_routes
        .merge(protected_routes)
        .merge(realtime_routes)
        .merge(admin_routes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request that took too long was answered without a body and without
    /// `X-Api-Version`, like a proxy that gives up.
    #[tokio::test]
    async fn a_timeout_is_an_answer_of_the_api() {
        use tower::ServiceExt;

        let pool = sqlx::PgPool::connect_lazy("postgres://nobody@127.0.0.1:9/nothing").unwrap();
        let state = AppState::new(
            Database::from_pool(Arc::new(pool)),
            None,
            Metrics::new(),
            Settings::load_for_testing(),
        );
        let slow = Router::new().fallback(std::future::pending::<()>);
        let request = axum::http::Request::get("/slow")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = with_middleware(slow, &state, Duration::from_millis(50))
            .with_state(state)
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::REQUEST_TIMEOUT);
        assert_eq!(response.headers()["x-api-version"], "1");
        let body = axum::body::to_bytes(response.into_body(), 1000)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], "REQUEST_TIMEOUT");
        assert!(body["message"].is_string());
    }

    #[test]
    fn bulk_body_limit_fits_100_default_free_jobs_and_respects_the_ceiling() {
        // Free plan cap (64 KiB) x 100 jobs is well past axum's 2 MiB default.
        assert!(bulk_body_limit_for(64 * 1024) >= 100 * 64 * 1024);
        // 1 MiB plan caps would need ~100 MiB: clamped to the ceiling.
        assert_eq!(bulk_body_limit_for(1024 * 1024), BULK_BODY_LIMIT_CEILING);
        assert_eq!(bulk_body_limit_for(usize::MAX), BULK_BODY_LIMIT_CEILING);
        // Tiny caps never go below the axum default.
        assert_eq!(bulk_body_limit_for(0), 2 * 1024 * 1024);
        assert_eq!(bulk_body_limit(), BULK_BODY_LIMIT_CEILING);
    }
}
