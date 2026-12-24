//! The columns each model is read from.

/// The column list of a table, for `SELECT` and `RETURNING`:
/// `concat!("SELECT ", columns!(jobs), " FROM jobs WHERE id = $1")`.
///
/// Never `*`. Postgres refuses to run a prepared statement whose result columns
/// have changed ("cached plan must not change result type"), and every pooled
/// connection keeps its statements. While statements said `*`, a release that
/// added a column to `jobs` broke the claims and lists of every server that was
/// still running the version before it.
///
/// A column added here must exist before this version starts: its migration
/// belongs to the same release or an earlier one.
macro_rules! columns {
    (api_keys) => {
        "id, organization_id, key_hash, key_prefix, name, queues, rate_limit, is_active, \
         created_at, last_used, expires_at, is_system"
    };
    (jobs) => {
        "id, organization_id, queue_name, status, payload, result, retry_count, max_retries, \
         last_error, created_at, scheduled_at, started_at, completed_at, expires_at, priority, \
         tags, timeout_seconds, parent_job_id, completion_webhook, completion_webhook_secret, \
         assigned_worker_id, lease_id, lease_expires_at, idempotency_key, updated_at, \
         workflow_id, dependency_mode, dependencies_met"
    };
    (organizations) => {
        "id, name, slug, plan_tier, billing_email, billing_email_verified_at, settings, \
         custom_limits, stripe_customer_id, stripe_subscription_id, stripe_subscription_status, \
         stripe_current_period_end, stripe_cancel_at_period_end, created_at, updated_at"
    };
    (outgoing_webhook_deliveries) => {
        "id, webhook_id, event, payload, status, status_code, response_body, error, attempts, \
         next_attempt_at, created_at, delivered_at, retry_claim_token, retry_claimed_at"
    };
    (outgoing_webhooks) => {
        "id, organization_id, name, url, secret, events, format, enabled, failure_count, \
         last_triggered_at, last_status, created_at, updated_at, \
         (SELECT h.disabled_reason FROM outgoing_webhook_health h \
          WHERE h.webhook_id = outgoing_webhooks.id AND NOT outgoing_webhooks.enabled) \
         AS disabled_reason"
    };
    (queue_config) => {
        "id, organization_id, queue_name, max_retries, default_timeout, rate_limit, enabled, \
         settings, created_at, updated_at"
    };
    (schedules) => {
        "id, organization_id, name, description, cron_expression, timezone, queue_name, \
         payload_template, priority, max_retries, timeout_seconds, is_active, last_run_at, \
         next_run_at, run_count, tags, metadata, created_at, updated_at"
    };
    (workers) => {
        "own_worker_id(organization_id, id) AS id, organization_id, queue_name, queue_names, hostname, worker_type, \
         max_concurrent_jobs, current_job_count, status, last_heartbeat, metadata, version, \
         created_at, updated_at, jobs_processed, jobs_failed"
    };
    (workflows) => {
        "id, organization_id, name, description, status, total_jobs, completed_jobs, \
         failed_jobs, created_at, started_at, completed_at, metadata"
    };
}
pub(crate) use columns;
