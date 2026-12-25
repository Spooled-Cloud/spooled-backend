//! Observability module for Spooled Backend
//!
//! This module provides logging, metrics, and tracing functionality.

pub mod tracing_config;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use axum::{
    extract::{MatchedPath, Request, State},
    middleware::Next,
    response::Response,
    routing::get,
    Router,
};
use prometheus::{
    Encoder, Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, Opts,
    Registry, TextEncoder,
};
use sqlx::PgPool;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

use crate::outgoing_webhooks::service::OutgoingWebhookService;

// Tracing configuration re-exports for advanced usage
#[allow(unused_imports)]
pub use tracing_config::{init_tracing as init_tracing_with_config, TracingConfig};

/// Start the log: JSON lines, or text to read.
pub fn init_tracing(json: bool) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("spooled_backend=debug,tower_http=debug,sqlx=warn"));

    let lines = tracing_subscriber::fmt::layer();
    let lines = if json {
        lines.json().boxed()
    } else {
        // Colours only for somebody who looks at a terminal.
        lines.with_ansi(std::io::stdout().is_terminal()).boxed()
    };
    tracing_subscriber::registry()
        .with(filter)
        .with(lines)
        .init();
}

/// Metrics collection
#[derive(Clone)]
pub struct Metrics {
    registry: Arc<Registry>,

    // Job metrics
    pub jobs_enqueued: IntCounter,
    pub jobs_completed: IntCounter,
    pub jobs_failed: IntCounter,
    pub jobs_retried: IntCounter,
    pub jobs_deadlettered: IntCounter,
    pub jobs_pending: IntGauge,
    pub jobs_processing: IntGauge,
    pub job_duration: Histogram,
    pub job_max_age_seconds: IntGauge,
    pub pending_deletion_age_seconds: IntGauge,

    // API metrics. Labels are bounded: HTTP method (known verbs, else `OTHER`),
    // the matched route template (`/api/v1/jobs/{id}`, `unmatched` for 404s,
    // never the raw path) and the status class (`2xx`).
    pub api_requests_total: IntCounterVec,
    pub api_request_duration: HistogramVec,

    // Worker metrics
    pub workers_active: IntGauge,
    pub workers_healthy: IntGauge,

    // Infrastructure metrics
    /// Connections currently checked out of the pool (size - idle).
    pub database_connections: IntGauge,
    /// Configured pool ceiling, so alerts can use a ratio instead of a constant.
    pub database_connections_max: IntGauge,
    /// Pool sampled on every scrape (set once by `AppState::new`).
    pool: Arc<OnceLock<PgPool>>,

    // Outgoing webhook delivery, sampled on every scrape like the pool gauges.
    /// Events for organizations' webhooks that were not stored, since start.
    pub outgoing_webhook_deliveries_dropped: IntCounter,
    /// Webhook events that are not stored yet.
    pub outgoing_webhook_queue_depth: IntGauge,
    /// Webhook requests in flight.
    pub outgoing_webhook_deliveries_in_flight: IntGauge,
    /// Completion webhooks of jobs that were not stored, since start.
    pub completion_webhooks_dropped: IntCounter,
    /// Webhook service sampled on every scrape (set once by `AppState::new`).
    outgoing_webhooks: Arc<OnceLock<Arc<OutgoingWebhookService>>>,
}

impl Metrics {
    /// Create a new metrics instance
    pub fn new() -> Self {
        let registry = Registry::new();

        // Job metrics
        let jobs_enqueued = IntCounter::new("spooled_jobs_enqueued_total", "Total jobs enqueued")
            .expect("metric creation failed");
        let jobs_completed = IntCounter::new(
            "spooled_jobs_completed_total",
            "Total jobs completed successfully",
        )
        .expect("metric creation failed");
        let jobs_failed = IntCounter::new("spooled_jobs_failed_total", "Total jobs failed")
            .expect("metric creation failed");
        let jobs_retried = IntCounter::new("spooled_jobs_retried_total", "Total job retries")
            .expect("metric creation failed");
        let jobs_deadlettered =
            IntCounter::new("spooled_jobs_deadlettered_total", "Total jobs moved to DLQ")
                .expect("metric creation failed");
        let jobs_pending = IntGauge::new("spooled_jobs_pending", "Number of pending jobs")
            .expect("metric creation failed");
        let jobs_processing = IntGauge::new(
            "spooled_jobs_processing",
            "Number of jobs currently processing",
        )
        .expect("metric creation failed");

        let job_duration_opts = HistogramOpts::new(
            "spooled_job_duration_seconds",
            "Job processing duration in seconds",
        )
        .buckets(vec![
            0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
        ]);
        let job_duration = Histogram::with_opts(job_duration_opts).expect("metric creation failed");

        let job_max_age_seconds = IntGauge::new(
            "spooled_job_max_age_seconds",
            "Age of oldest pending job in seconds",
        )
        .expect("metric creation failed");
        let pending_deletion_age_seconds = IntGauge::new(
            "spooled_pending_deletion_age_seconds",
            "Age of the oldest deletion of a queue or organization that is not finished, in seconds",
        )
        .expect("metric creation failed");

        // API metrics
        let api_requests_total = IntCounterVec::new(
            Opts::new("spooled_api_requests_total", "Total API requests"),
            &["method", "route", "status"],
        )
        .expect("metric creation failed");

        let api_request_duration_opts = HistogramOpts::new(
            "spooled_api_request_duration_seconds",
            "API request duration in seconds",
        )
        .buckets(vec![
            0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
        ]);
        let api_request_duration =
            HistogramVec::new(api_request_duration_opts, &["method", "route"])
                .expect("metric creation failed");

        // Worker metrics
        let workers_active = IntGauge::new("spooled_workers_active", "Number of active workers")
            .expect("metric creation failed");
        let workers_healthy = IntGauge::new("spooled_workers_healthy", "Number of healthy workers")
            .expect("metric creation failed");

        // Infrastructure metrics
        let database_connections = IntGauge::new(
            "spooled_database_connections_active",
            "Active database connections",
        )
        .expect("metric creation failed");
        let database_connections_max = IntGauge::new(
            "spooled_database_connections_max",
            "Configured maximum size of the database pool",
        )
        .expect("metric creation failed");

        // Outgoing webhook delivery
        let outgoing_webhook_deliveries_dropped = IntCounter::new(
            "spooled_outgoing_webhook_deliveries_dropped_total",
            "Outgoing webhook events not stored: too many at once, too many waiting for one webhook, or a database error",
        )
        .expect("metric creation failed");
        let outgoing_webhook_queue_depth = IntGauge::new(
            "spooled_outgoing_webhook_queue_depth",
            "Outgoing webhook events not stored in the database yet",
        )
        .expect("metric creation failed");
        let outgoing_webhook_deliveries_in_flight = IntGauge::new(
            "spooled_outgoing_webhook_deliveries_in_flight",
            "Outgoing webhook requests in flight",
        )
        .expect("metric creation failed");
        let completion_webhooks_dropped = IntCounter::new(
            "spooled_completion_webhooks_dropped_total",
            "Completion webhooks of jobs not stored: too many at once or waiting, or a database error",
        )
        .expect("metric creation failed");

        // Register all metrics
        registry.register(Box::new(jobs_enqueued.clone())).unwrap();
        registry.register(Box::new(jobs_completed.clone())).unwrap();
        registry.register(Box::new(jobs_failed.clone())).unwrap();
        registry.register(Box::new(jobs_retried.clone())).unwrap();
        registry
            .register(Box::new(jobs_deadlettered.clone()))
            .unwrap();
        registry.register(Box::new(jobs_pending.clone())).unwrap();
        registry
            .register(Box::new(jobs_processing.clone()))
            .unwrap();
        registry.register(Box::new(job_duration.clone())).unwrap();
        registry
            .register(Box::new(job_max_age_seconds.clone()))
            .unwrap();
        registry
            .register(Box::new(pending_deletion_age_seconds.clone()))
            .unwrap();
        registry
            .register(Box::new(api_requests_total.clone()))
            .unwrap();
        registry
            .register(Box::new(api_request_duration.clone()))
            .unwrap();
        registry.register(Box::new(workers_active.clone())).unwrap();
        registry
            .register(Box::new(workers_healthy.clone()))
            .unwrap();
        registry
            .register(Box::new(database_connections.clone()))
            .unwrap();
        registry
            .register(Box::new(database_connections_max.clone()))
            .unwrap();
        registry
            .register(Box::new(outgoing_webhook_deliveries_dropped.clone()))
            .unwrap();
        registry
            .register(Box::new(outgoing_webhook_queue_depth.clone()))
            .unwrap();
        registry
            .register(Box::new(outgoing_webhook_deliveries_in_flight.clone()))
            .unwrap();
        registry
            .register(Box::new(completion_webhooks_dropped.clone()))
            .unwrap();

        Self {
            registry: Arc::new(registry),
            jobs_enqueued,
            jobs_completed,
            jobs_failed,
            jobs_retried,
            jobs_deadlettered,
            jobs_pending,
            jobs_processing,
            job_duration,
            job_max_age_seconds,
            pending_deletion_age_seconds,
            api_requests_total,
            api_request_duration,
            workers_active,
            workers_healthy,
            database_connections,
            database_connections_max,
            pool: Arc::new(OnceLock::new()),
            outgoing_webhook_deliveries_dropped,
            outgoing_webhook_queue_depth,
            outgoing_webhook_deliveries_in_flight,
            completion_webhooks_dropped,
            outgoing_webhooks: Arc::new(OnceLock::new()),
        }
    }

    /// Attach the database pool whose usage is sampled on every scrape. The
    /// first pool wins; clones of `Metrics` share it.
    pub fn attach_pool(&self, pool: PgPool) {
        let _ = self.pool.set(pool);
    }

    /// Refresh the pool gauges from the attached pool (no-op until attached).
    fn sample_pool(&self) {
        if let Some(pool) = self.pool.get() {
            let in_use = (i64::from(pool.size()) - pool.num_idle() as i64).max(0);
            self.database_connections.set(in_use);
            self.database_connections_max
                .set(i64::from(pool.options().get_max_connections()));
        }
    }

    /// Attach the outgoing webhook service whose delivery counters are sampled
    /// on every scrape. The first service wins; clones of `Metrics` share it.
    pub fn attach_outgoing_webhooks(&self, service: Arc<OutgoingWebhookService>) {
        let _ = self.outgoing_webhooks.set(service);
    }

    /// Refresh the webhook delivery series. The drop counts are monotonic
    /// counts kept by the service, so each counter advances by what its count
    /// gained since the last scrape.
    fn sample_outgoing_webhooks(&self) {
        fn advance(counter: &IntCounter, total: u64) {
            let seen = counter.get();
            if total > seen {
                counter.inc_by(total - seen);
            }
        }
        if let Some(service) = self.outgoing_webhooks.get() {
            advance(
                &self.outgoing_webhook_deliveries_dropped,
                service.deliveries_dropped(),
            );
            advance(
                &self.completion_webhooks_dropped,
                service.completions_dropped(),
            );
            self.outgoing_webhook_queue_depth
                .set(i64::try_from(service.deliveries_queued()).unwrap_or(i64::MAX));
            self.outgoing_webhook_deliveries_in_flight
                .set(i64::try_from(service.deliveries_in_flight()).unwrap_or(i64::MAX));
        }
    }

    /// Refresh every series sampled at scrape time.
    fn sample(&self) {
        self.sample_pool();
        self.sample_outgoing_webhooks();
    }

    /// Record one finished HTTP request.
    pub fn observe_http_request(&self, method: &str, route: &str, status: u16, elapsed_secs: f64) {
        let method = normalize_method(method);
        self.api_requests_total
            .with_label_values(&[method, route, status_class(status)])
            .inc();
        self.api_request_duration
            .with_label_values(&[method, route])
            .observe(elapsed_secs);
    }

    /// Encode metrics to Prometheus format
    pub fn encode(&self) -> String {
        self.sample();
        let encoder = TextEncoder::new();
        let metric_families = self.registry.gather();
        let mut buffer = Vec::new();
        encoder.encode(&metric_families, &mut buffer).unwrap();
        String::from_utf8(buffer).unwrap()
    }

    /// Get all metric families for Prometheus scraping
    pub fn gather(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.sample();
        self.registry.gather()
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Known HTTP verbs only: the method is client-controlled and must not grow the
/// label set.
fn normalize_method(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        _ => "OTHER",
    }
}

fn status_class(status: u16) -> &'static str {
    match status / 100 {
        1 => "1xx",
        2 => "2xx",
        3 => "3xx",
        4 => "4xx",
        5 => "5xx",
        _ => "other",
    }
}

/// Route label for requests the router did not match (404s, scanners).
const UNMATCHED_ROUTE: &str = "unmatched";

/// Tower layer (via `axum::middleware::from_fn_with_state`) feeding
/// `spooled_api_requests_total` and `spooled_api_request_duration_seconds`.
///
/// The route label is the matched route template, never the request path, so
/// ids and scanner noise cannot create new series.
pub async fn track_http_metrics(
    State(metrics): State<Arc<Metrics>>,
    request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let method = request.method().as_str().to_owned();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_owned())
        .unwrap_or_else(|| UNMATCHED_ROUTE.to_string());

    let response = next.run(request).await;

    metrics.observe_http_request(
        &method,
        &route,
        response.status().as_u16(),
        started.elapsed().as_secs_f64(),
    );
    response
}

/// Constant-time string comparison to prevent timing attacks
///
fn constant_time_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;

    // If lengths differ, pad to prevent length-based timing leaks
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

    // Constant-time comparison
    let bytes_eq: bool = a_bytes.ct_eq(&b_bytes).into();

    // Length must also match
    a.len() == b.len() && bytes_eq
}

/// Simple in-memory rate limiter for metrics endpoint
/// Fixed race condition in window reset using compare_exchange
struct MetricsRateLimiter {
    requests: std::sync::atomic::AtomicU64,
    window_start: std::sync::atomic::AtomicU64,
}

impl MetricsRateLimiter {
    const MAX_REQUESTS_PER_MINUTE: u64 = 60; // 1 request per second average
    /// Grace period at window boundary to prevent burst bypass
    const WINDOW_GRACE_SECS: u64 = 5;

    fn new() -> Self {
        Self {
            requests: std::sync::atomic::AtomicU64::new(0),
            window_start: std::sync::atomic::AtomicU64::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            ),
        }
    }

    /// Use atomic compare_exchange to prevent race condition
    /// where multiple threads could reset window and bypass rate limit
    fn check_rate_limit(&self) -> bool {
        use std::sync::atomic::Ordering;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        loop {
            let window_start = self.window_start.load(Ordering::Acquire);

            // Check if window needs reset (60+ seconds elapsed)
            if now - window_start >= 60 + Self::WINDOW_GRACE_SECS {
                // Use compare_exchange to atomically reset window
                // Only one thread will succeed, others will retry
                match self.window_start.compare_exchange(
                    window_start,
                    now,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        // Successfully reset window, this is the first request
                        self.requests.store(1, Ordering::Release);
                        return true;
                    }
                    Err(_) => {
                        // Another thread reset the window, retry with new window
                        continue;
                    }
                }
            }

            // Window is current, increment counter
            let requests = self.requests.fetch_add(1, Ordering::AcqRel);
            return requests < Self::MAX_REQUESTS_PER_MINUTE;
        }
    }
}

/// Start the metrics server.
///
/// Auth: when `METRICS_TOKEN` is set the endpoint requires
/// `Authorization: Bearer <token>` (constant-time compared). When it is NOT set
/// the endpoint is UNAUTHENTICATED — it binds to the configured host (`0.0.0.0`
/// by default so an in-cluster Prometheus can scrape it), so anyone able to
/// reach the port can read the metrics. There is no localhost-only enforcement;
/// restrict access with `METRICS_TOKEN` and/or network policy. A warning is
/// logged at startup when no token is configured.
///
/// Returns an error (bind failure or server error) instead of panicking, so the
/// task that supervises the `JoinHandle` can report it.
pub async fn start_metrics_server(
    addr: SocketAddr,
    metrics: Arc<Metrics>,
    metrics_token: Option<String>,
) -> Result<()> {
    let metrics_clone = metrics.clone();
    let token = metrics_token.clone();
    let rate_limiter = Arc::new(MetricsRateLimiter::new());
    let rate_limiter_clone = rate_limiter.clone();

    let app = Router::new()
        .route(
            "/metrics",
            get(move |headers: axum::http::HeaderMap| {
                let rate_limiter = rate_limiter_clone.clone();
                let metrics = metrics_clone.clone();
                let token = token.clone();
                async move {
                    // Check rate limit before processing
                    if !rate_limiter.check_rate_limit() {
                        return (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            "Rate limit exceeded for metrics endpoint".to_string(),
                        );
                    }

                    // Validate metrics access token if configured
                    if let Some(ref expected_token) = token {
                        let auth_header =
                            headers.get("Authorization").and_then(|v| v.to_str().ok());

                        match auth_header {
                            Some(auth) if auth.starts_with("Bearer ") => {
                                let provided_token = &auth[7..];
                                // Use constant-time comparison to prevent timing attacks
                                if !constant_time_eq(provided_token, expected_token) {
                                    return (
                                        axum::http::StatusCode::UNAUTHORIZED,
                                        "Invalid metrics token".to_string(),
                                    );
                                }
                            }
                            _ => {
                                return (
                                    axum::http::StatusCode::UNAUTHORIZED,
                                    "Metrics endpoint requires Authorization: Bearer <token>"
                                        .to_string(),
                                );
                            }
                        }
                    }

                    (axum::http::StatusCode::OK, metrics.encode())
                }
            }),
        )
        .route("/health", get(|| async { "OK" }))
        .route("/ready", get(|| async { "READY" })); // Added readiness probe

    tracing::info!(%addr, token_required = metrics_token.is_some(), "Metrics server starting");

    if metrics_token.is_none() {
        tracing::warn!(
            %addr,
            "Metrics endpoint is UNAUTHENTICATED (METRICS_TOKEN not set) and bound to {addr} — \
             anyone able to reach this address can scrape internal metrics. Set METRICS_TOKEN \
             and/or restrict access with network policy in production."
        );
    }

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("Failed to bind metrics server on {addr}"))?;
    axum::serve(listener, app)
        .await
        .context("Metrics server failed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metrics_creation() {
        let metrics = Metrics::new();
        metrics.jobs_enqueued.inc();
        metrics.jobs_pending.set(10);

        let output = metrics.encode();
        assert!(output.contains("spooled_jobs_enqueued_total"));
        assert!(output.contains("spooled_jobs_pending"));
    }

    #[test]
    fn test_histogram_observation() {
        let metrics = Metrics::new();
        metrics.job_duration.observe(0.5);
        metrics.job_duration.observe(1.5);

        let output = metrics.encode();
        assert!(output.contains("spooled_job_duration_seconds"));
    }

    #[test]
    fn test_all_counter_metrics() {
        let metrics = Metrics::new();

        // Test all counters
        metrics.jobs_enqueued.inc();
        metrics.jobs_completed.inc();
        metrics.jobs_failed.inc();
        metrics.jobs_retried.inc();
        metrics.jobs_deadlettered.inc();

        let output = metrics.encode();
        assert!(output.contains("spooled_jobs_enqueued_total"));
        assert!(output.contains("spooled_jobs_completed_total"));
        assert!(output.contains("spooled_jobs_failed_total"));
        assert!(output.contains("spooled_jobs_retried_total"));
        assert!(output.contains("spooled_jobs_deadlettered_total"));
    }

    #[test]
    fn test_all_gauge_metrics() {
        let metrics = Metrics::new();

        // Test all gauges
        metrics.jobs_pending.set(100);
        metrics.jobs_processing.set(50);
        metrics.job_max_age_seconds.set(3600);
        metrics.workers_active.set(10);
        metrics.workers_healthy.set(8);
        metrics.database_connections.set(20);

        let output = metrics.encode();
        // Check that all gauge metrics are present in output
        assert!(output.contains("spooled_jobs_pending"));
        assert!(output.contains("spooled_jobs_processing"));
        assert!(output.contains("spooled_job_max_age_seconds"));
        assert!(output.contains("spooled_workers_active"));
        assert!(output.contains("spooled_workers_healthy"));
        assert!(output.contains("spooled_database_connections"));
        // Check values (may have different formats)
        assert!(output.contains("100"));
        assert!(output.contains("50"));
        assert!(output.contains("3600"));
    }

    #[test]
    fn test_counter_inc_by() {
        let metrics = Metrics::new();

        metrics.jobs_enqueued.inc_by(5);
        metrics.jobs_retried.inc_by(3);

        let output = metrics.encode();
        assert!(output.contains("spooled_jobs_enqueued_total 5"));
        assert!(output.contains("spooled_jobs_retried_total 3"));
    }

    #[test]
    fn test_gauge_inc_dec() {
        let metrics = Metrics::new();

        metrics.jobs_pending.set(0);
        metrics.jobs_pending.inc();
        metrics.jobs_pending.inc();
        metrics.jobs_pending.inc();

        let output = metrics.encode();
        assert!(output.contains("spooled_jobs_pending 3"));

        metrics.jobs_pending.dec();
        let output = metrics.encode();
        assert!(output.contains("spooled_jobs_pending 2"));
    }

    #[test]
    fn test_histogram_buckets() {
        let metrics = Metrics::new();

        // Observe values in different buckets
        metrics.job_duration.observe(0.001); // Very fast
        metrics.job_duration.observe(0.1); // Fast
        metrics.job_duration.observe(1.0); // Normal
        metrics.job_duration.observe(10.0); // Slow
        metrics.job_duration.observe(100.0); // Very slow

        let output = metrics.encode();
        assert!(output.contains("spooled_job_duration_seconds_bucket"));
        assert!(output.contains("spooled_job_duration_seconds_count 5"));
    }

    #[test]
    fn test_api_metrics() {
        let metrics = Metrics::new();

        for _ in 0..3 {
            metrics.observe_http_request("GET", "/api/v1/jobs/{id}", 200, 0.01);
        }

        let output = metrics.encode();
        assert!(output.contains(
            r#"spooled_api_requests_total{method="GET",route="/api/v1/jobs/{id}",status="2xx"} 3"#
        ));
    }

    #[test]
    fn test_api_request_duration() {
        let metrics = Metrics::new();

        metrics.observe_http_request("POST", "/api/v1/jobs", 201, 0.050); // 50ms
        metrics.observe_http_request("POST", "/api/v1/jobs", 201, 0.100); // 100ms
        metrics.observe_http_request("POST", "/api/v1/jobs", 500, 0.500); // 500ms

        let output = metrics.encode();
        assert!(output.contains("spooled_api_request_duration_seconds"));
        assert!(output.contains(
            r#"spooled_api_request_duration_seconds_count{method="POST",route="/api/v1/jobs"} 3"#
        ));
    }

    #[test]
    fn test_metrics_default() {
        let metrics = Metrics::default();
        assert!(!metrics.encode().is_empty());
    }

    #[test]
    fn test_metrics_gather() {
        let metrics = Metrics::new();
        metrics.jobs_enqueued.inc();

        let families = metrics.gather();
        assert!(!families.is_empty());
    }

    #[test]
    fn http_metric_labels_are_bounded() {
        let metrics = Metrics::new();
        metrics.observe_http_request("PURGE-0001", "unmatched", 404, 0.001);
        metrics.observe_http_request("PURGE-0002", "unmatched", 799, 0.001);

        let output = metrics.encode();
        assert!(output.contains(r#"method="OTHER",route="unmatched",status="4xx""#));
        assert!(output.contains(r#"method="OTHER",route="unmatched",status="other""#));
        assert!(!output.contains("PURGE"));
    }

    #[test]
    fn pool_gauges_stay_zero_until_a_pool_is_attached() {
        let metrics = Metrics::new();
        let output = metrics.encode();
        assert!(output.contains("spooled_database_connections_active 0"));
        assert!(output.contains("spooled_database_connections_max 0"));
        assert!(!output.contains("spooled_redis_operations_total"));
    }
}
