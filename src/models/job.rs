//! Job model and related types
//!
//! Jobs are the core unit of work in Spooled. Each job represents a task
//! to be processed by a worker.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use validator::Validate;

use crate::security::{validate_webhook_url as validate_url_ssrf, UrlValidationOptions};

/// Job status enumeration
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    /// Job is waiting to be processed
    #[default]
    Pending,
    /// Job is scheduled for future execution
    Scheduled,
    /// Job is currently being processed
    Processing,
    /// Job completed successfully
    Completed,
    /// Job failed and will not be retried
    Failed,
    /// Job failed after max retries
    Deadletter,
    /// Job was cancelled
    Cancelled,
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobStatus::Pending => write!(f, "pending"),
            JobStatus::Scheduled => write!(f, "scheduled"),
            JobStatus::Processing => write!(f, "processing"),
            JobStatus::Completed => write!(f, "completed"),
            JobStatus::Failed => write!(f, "failed"),
            JobStatus::Deadletter => write!(f, "deadletter"),
            JobStatus::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl TryFrom<String> for JobStatus {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        match s.as_str() {
            "pending" => Ok(JobStatus::Pending),
            "scheduled" => Ok(JobStatus::Scheduled),
            "processing" => Ok(JobStatus::Processing),
            "completed" => Ok(JobStatus::Completed),
            "failed" => Ok(JobStatus::Failed),
            "deadletter" => Ok(JobStatus::Deadletter),
            "cancelled" => Ok(JobStatus::Cancelled),
            _ => Err(format!("Invalid job status: {}", s)),
        }
    }
}

/// Job entity representing a unit of work
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Job {
    /// Unique identifier
    pub id: String,
    /// Organization that owns this job
    pub organization_id: String,
    /// Queue this job belongs to
    pub queue_name: String,
    /// Current status
    pub status: String,
    /// Job payload (JSON)
    pub payload: serde_json::Value,
    /// Result after completion (JSON)
    pub result: Option<serde_json::Value>,
    /// Number of retry attempts
    pub retry_count: i32,
    /// Maximum retry attempts
    pub max_retries: i32,
    /// Last error message
    pub last_error: Option<String>,
    /// Creation timestamp
    pub created_at: DateTime<Utc>,
    /// Scheduled execution time
    pub scheduled_at: Option<DateTime<Utc>>,
    /// When processing started
    pub started_at: Option<DateTime<Utc>>,
    /// When job completed
    pub completed_at: Option<DateTime<Utc>>,
    /// Job expiration time
    pub expires_at: Option<DateTime<Utc>>,
    /// Priority (higher = more urgent)
    pub priority: i32,
    /// Optional tags for filtering
    pub tags: Option<serde_json::Value>,
    /// Timeout in seconds
    pub timeout_seconds: i32,
    /// Parent job ID for DAG workflows
    pub parent_job_id: Option<String>,
    /// Webhook URL for completion notification
    pub completion_webhook: Option<String>,
    /// Optional HMAC secret for `completion_webhook` (never serialized in API responses)
    #[serde(skip_serializing)]
    pub completion_webhook_secret: Option<String>,
    /// Assigned worker ID
    pub assigned_worker_id: Option<String>,
    /// Current lease ID
    pub lease_id: Option<String>,
    /// Lease expiration time
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// Idempotency key for deduplication
    pub idempotency_key: Option<String>,
    /// Last update timestamp
    pub updated_at: DateTime<Utc>,
    /// Workflow ID this job belongs to (from migration 20241209000003)
    pub workflow_id: Option<String>,
    /// Dependency mode: 'all' (all deps must complete) or 'any' (any dep completes)
    pub dependency_mode: Option<String>,
    /// Whether all dependencies are met and job can be processed
    pub dependencies_met: Option<bool>,
}

/// Maximum payload size in bytes (1MB)
pub const MAX_JOB_PAYLOAD_SIZE: usize = 1024 * 1024;

/// `last_error` the scheduler's dependency sweep writes on a pending job it
/// cancels because its `parent_job_id` failed, was dead-lettered or cancelled.
pub const PARENT_FAILED_CANCEL_REASON: &str = "Parent job failed or was deadlettered";

/// `last_error` the scheduler's dependency sweep writes on a pending job it
/// cancels because a `job_dependencies` entry can no longer complete.
pub const DEPENDENCY_FAILED_CANCEL_REASON: &str = "Dependency job failed or was deadlettered";

/// Both sweep reasons. A job or DLQ retry re-opens only dependents cancelled
/// with one of these; a job someone cancelled stays cancelled.
pub const DEPENDENCY_CANCEL_REASONS: &[&str] =
    &[DEPENDENCY_FAILED_CANCEL_REASON, PARENT_FAILED_CANCEL_REASON];

/// Validate webhook URL for SSRF protection
///
/// Uses the centralized URL validator from the security module.
fn validate_webhook_url(url: &str) -> Result<(), validator::ValidationError> {
    let options = UrlValidationOptions::default();
    validate_url_ssrf(url, &options).map_err(|e| {
        let mut err = validator::ValidationError::new("invalid_webhook_url");
        err.message = Some(std::borrow::Cow::Owned(e.to_string()));
        err
    })
}

/// Validate job payload size
fn validate_payload_size(payload: &serde_json::Value) -> Result<(), validator::ValidationError> {
    let json_str = serde_json::to_string(payload).unwrap_or_default();
    if json_str.len() > MAX_JOB_PAYLOAD_SIZE {
        let mut err = validator::ValidationError::new("payload_too_large");
        err.message = Some(std::borrow::Cow::Owned(format!(
            "Payload too large: {} bytes (max: {} bytes)",
            json_str.len(),
            MAX_JOB_PAYLOAD_SIZE
        )));
        return Err(err);
    }
    if contains_nul(payload) {
        let mut err = validator::ValidationError::new("payload_contains_nul");
        err.message = Some(std::borrow::Cow::Borrowed(
            "Payload must not contain the NUL character (\\u0000)",
        ));
        return Err(err);
    }
    Ok(())
}

/// Refuse U+0000 in a text the caller wants stored. Postgres holds it neither in
/// `text` nor in `jsonb`, so such a request failed with a 500 that asks for a
/// repeat instead of being refused as invalid input.
pub(crate) fn validate_no_nul(text: &str) -> Result<(), validator::ValidationError> {
    if text.contains('\0') {
        return Err(nul_error());
    }
    Ok(())
}

/// [`validate_no_nul`] for every string and object key of a JSON value.
pub(crate) fn validate_json_no_nul(
    value: &serde_json::Value,
) -> Result<(), validator::ValidationError> {
    if contains_nul(value) {
        return Err(nul_error());
    }
    Ok(())
}

fn nul_error() -> validator::ValidationError {
    let mut err = validator::ValidationError::new("contains_nul");
    err.message = Some(std::borrow::Cow::Borrowed(NUL_REFUSED));
    err
}

/// The message for a request the database refuses because of U+0000.
pub const NUL_REFUSED: &str = "Text must not contain the NUL character (\\u0000)";

/// JSON text of a job result as Postgres can store it: without U+0000 in its
/// strings and keys. An ack is never refused for its wording. It used to fail
/// every time, and the finished job ran again until its retries were used up.
pub fn result_text(result: &serde_json::Value) -> String {
    fn strip(value: &serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match value {
            Value::String(s) => Value::String(s.replace('\0', "")),
            Value::Array(items) => Value::Array(items.iter().map(strip).collect()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (key.replace('\0', ""), strip(item)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    if contains_nul(result) {
        strip(result).to_string()
    } else {
        result.to_string()
    }
}

/// Whether any string or object key in `value` holds U+0000.
pub(crate) fn contains_nul(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => s.contains('\0'),
        serde_json::Value::Array(items) => items.iter().any(contains_nul),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(key, item)| key.contains('\0') || contains_nul(item)),
        _ => false,
    }
}

/// A blank idempotency key means "no key".
///
/// Clients that always send the field (`idempotency_key: key ?? ""`) used to
/// collapse every keyless job of the org onto the first one: `""` is a value to
/// the unique index, so each later job answered 200 with the first job's id and
/// was never created. gRPC already treated an empty key as absent.
pub fn normalize_idempotency_key(key: Option<String>) -> Option<String> {
    key.filter(|k| !k.trim().is_empty())
}

/// Replay of a key whose job is outside the caller's queue scope.
///
/// The key stays unique per organization. The caller is allowed to use the
/// queue it named, so this is not a permission error, and the other job's id
/// is not part of the message.
pub const IDEMPOTENCY_KEY_IN_USE: &str = "Idempotency key is already in use";

/// Maximum tags size in bytes (64KB)
const MAX_TAGS_SIZE: usize = 64 * 1024;

/// Validate tags size
fn validate_tags_size(tags: &serde_json::Value) -> Result<(), validator::ValidationError> {
    let json_str = serde_json::to_string(tags).unwrap_or_default();
    if json_str.len() > MAX_TAGS_SIZE {
        let mut err = validator::ValidationError::new("tags_too_large");
        err.message = Some(std::borrow::Cow::Owned(format!(
            "Tags too large: {} bytes (max: {} bytes)",
            json_str.len(),
            MAX_TAGS_SIZE
        )));
        return Err(err);
    }
    if contains_nul(tags) {
        let mut err = validator::ValidationError::new("tags_contain_nul");
        err.message = Some(std::borrow::Cow::Borrowed(
            "Tags must not contain the NUL character (\\u0000)",
        ));
        return Err(err);
    }
    Ok(())
}

/// A queue name `POST /jobs` and `POST /jobs/claim` will accept.
///
/// Workflows, schedules and inbound webhooks used to store longer names (and
/// schedules stored names with spaces). Claim then rejected the job, so it
/// sat pending forever. Every path that inserts a job must use this.
pub fn is_claimable_queue_name(name: &str) -> bool {
    let len = name.chars().count();
    (1..=100).contains(&len) && validate_queue_name_chars(name).is_ok()
}

/// Validate queue name characters
pub(crate) fn validate_queue_name_chars(name: &str) -> Result<(), validator::ValidationError> {
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        let mut err = validator::ValidationError::new("invalid_queue_name");
        err.message = Some(std::borrow::Cow::Borrowed(
            "Queue name can only contain alphanumeric characters, dashes, underscores, and dots",
        ));
        return Err(err);
    }
    if name.starts_with('.') || name.starts_with('-') {
        let mut err = validator::ValidationError::new("invalid_queue_name");
        err.message = Some(std::borrow::Cow::Borrowed(
            "Queue name cannot start with dots or dashes",
        ));
        return Err(err);
    }
    Ok(())
}

/// Request to create a new job
///
#[derive(Debug, Deserialize, Validate)]
pub struct CreateJobRequest {
    /// Queue name (required)
    #[validate(length(min = 1, max = 100, message = "Queue name must be 1-100 characters"))]
    #[validate(custom(function = "validate_queue_name_chars"))]
    pub queue_name: String,

    /// Job payload (required)
    /// Validated for size
    #[validate(custom(function = "validate_payload_size"))]
    pub payload: serde_json::Value,

    /// Priority (default: 0)
    #[validate(range(min = -100, max = 100, message = "Priority must be between -100 and 100"))]
    pub priority: Option<i32>,

    /// Maximum retries (default: 3)
    #[validate(range(min = 0, max = 100, message = "Max retries must be between 0 and 100"))]
    pub max_retries: Option<i32>,

    /// Timeout in seconds (default: 300)
    #[validate(range(
        min = 1,
        max = 86400,
        message = "Timeout must be between 1 and 86400 seconds"
    ))]
    pub timeout_seconds: Option<i32>,

    /// Scheduled execution time (optional)
    pub scheduled_at: Option<DateTime<Utc>>,

    /// Job expiration time (optional)
    pub expires_at: Option<DateTime<Utc>>,

    /// Tags for filtering (optional, max 64KB)
    /// Now validated for size
    #[validate(custom(function = "validate_tags_size"))]
    pub tags: Option<serde_json::Value>,

    /// Parent job ID for DAG workflows (optional)
    #[validate(custom(function = "validate_no_nul"))]
    pub parent_job_id: Option<String>,

    /// Webhook URL for completion notification (optional)
    #[validate(custom(function = "validate_webhook_url"))]
    pub completion_webhook: Option<String>,

    /// Optional HMAC secret for the completion webhook (same scheme as org outgoing webhooks).
    /// When set, delivery includes `X-Spooled-Timestamp` + `X-Spooled-Signature`.
    #[validate(length(
        max = 255,
        message = "Completion webhook secret must be at most 255 characters"
    ))]
    #[validate(custom(function = "validate_no_nul"))]
    pub completion_webhook_secret: Option<String>,

    /// Idempotency key for deduplication (optional)
    #[validate(length(max = 255, message = "Idempotency key must be at most 255 characters"))]
    #[validate(custom(function = "validate_no_nul"))]
    pub idempotency_key: Option<String>,
}

/// Response after creating a job
#[derive(Debug, Serialize)]
pub struct CreateJobResponse {
    /// Job ID (new or existing if idempotent)
    pub id: String,
    /// Whether this was a new job or existing (idempotent)
    pub created: bool,
}

/// Request to claim jobs for processing (worker polling)
///
/// Used by workers to atomically lease jobs from a queue.
#[derive(Debug, Deserialize, Validate)]
pub struct ClaimJobsRequest {
    /// Queue name to claim from
    #[validate(length(min = 1, max = 100, message = "Queue name must be 1-100 characters"))]
    #[validate(custom(function = "validate_queue_name_chars"))]
    pub queue_name: String,

    /// Worker identifier (should come from /api/v1/workers/register)
    #[validate(length(min = 1, max = 255, message = "Worker ID must be 1-255 characters"))]
    pub worker_id: String,

    /// Maximum number of jobs to claim (default: 1, max: 100)
    #[validate(range(min = 1, max = 100, message = "Limit must be between 1 and 100"))]
    pub limit: Option<i32>,

    /// Lease duration for claimed jobs (in seconds).
    /// Internally bounded to a safe range by the queue implementation.
    #[validate(range(
        min = 5,
        max = 3600,
        message = "Lease duration must be between 5 and 3600 seconds"
    ))]
    pub lease_duration_secs: Option<i64>,
}

/// Minimal job payload for worker processing.
/// Avoids returning internal fields that workers don't need.
#[derive(Debug, Clone, Serialize)]
pub struct ClaimedJob {
    pub id: String,
    pub queue_name: String,
    pub payload: serde_json::Value,
    pub retry_count: i32,
    pub max_retries: i32,
    pub timeout_seconds: i32,
    pub lease_expires_at: Option<DateTime<Utc>>,
    /// Fencing token for this lease. Echo it back in complete/fail/heartbeat
    /// so the operation applies only to the lease this worker actually holds.
    pub lease_id: Option<String>,
}

impl From<Job> for ClaimedJob {
    fn from(j: Job) -> Self {
        Self {
            id: j.id,
            queue_name: j.queue_name,
            payload: j.payload,
            retry_count: j.retry_count,
            max_retries: j.max_retries,
            timeout_seconds: j.timeout_seconds,
            lease_expires_at: j.lease_expires_at,
            lease_id: j.lease_id,
        }
    }
}

/// Response for job claiming
#[derive(Debug, Serialize)]
pub struct ClaimJobsResponse {
    pub jobs: Vec<ClaimedJob>,
}

/// Request to complete (ack) a job
#[derive(Debug, Deserialize, Validate)]
pub struct CompleteJobRequest {
    /// Worker identifier (must match the worker that leased the job)
    #[validate(length(min = 1, max = 255, message = "Worker ID must be 1-255 characters"))]
    pub worker_id: String,

    /// Optional result payload. NUL characters are removed (see [`result_text`]).
    pub result: Option<serde_json::Value>,

    /// Lease fencing token from the claim response; the completion succeeds
    /// only if it matches the job's current lease. Required: it was declared
    /// optional, but a call without it can never match a lease and was answered
    /// 409 LEASE_EXPIRED instead of saying the field is missing (now a 422).
    #[validate(length(min = 1, max = 255, message = "Lease ID must be 1-255 characters"))]
    pub lease_id: String,
}

/// Longest failure message stored for a job, in bytes (REST and gRPC).
pub const MAX_FAILURE_MESSAGE_BYTES: usize = 4096;
/// Appended to a failure message cut at [`MAX_FAILURE_MESSAGE_BYTES`].
pub const FAILURE_TRUNCATION_SUFFIX: &str = "... [truncated]";

/// Make any worker-supplied failure text storable.
///
/// The failure must always be recorded: REST used to reject an empty or
/// over-long `error` with 400, and SDK workers that forwarded an exception's
/// text unmodified then left the job `processing` until its lease expired.
/// U+0000, which Postgres cannot store, is removed; empty text becomes "Job
/// failed"; long text is cut at a character boundary.
pub fn normalize_failure_message(raw: &str) -> String {
    let message = raw.replace('\0', "");
    let message = message.trim();
    if message.is_empty() {
        return "Job failed".to_string();
    }
    if message.len() <= MAX_FAILURE_MESSAGE_BYTES {
        return message.to_string();
    }
    let max_prefix_len = MAX_FAILURE_MESSAGE_BYTES - FAILURE_TRUNCATION_SUFFIX.len();
    let boundary = message
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|index| *index <= max_prefix_len)
        .last()
        .unwrap_or(0);
    format!("{}{}", &message[..boundary], FAILURE_TRUNCATION_SUFFIX)
}

/// Request to fail a job (triggers retry or DLQ based on retry_count/max_retries)
#[derive(Debug, Deserialize, Validate)]
pub struct FailJobRequest {
    /// Worker identifier (must match the worker that leased the job)
    #[validate(length(min = 1, max = 255, message = "Worker ID must be 1-255 characters"))]
    pub worker_id: String,

    /// Error message. Any text is accepted and normalised with
    /// [`normalize_failure_message`] (NUL is removed, empty becomes "Job failed",
    /// long text is truncated), so a failure is never rejected for its wording.
    pub error: String,

    /// Lease fencing token from the claim response; the failure succeeds only
    /// if it matches the job's current lease. Required (see
    /// [`CompleteJobRequest::lease_id`]).
    #[validate(length(min = 1, max = 255, message = "Lease ID must be 1-255 characters"))]
    pub lease_id: String,
}

/// Request to give a claimed job back
#[derive(Debug, Deserialize, Validate)]
pub struct ReleaseJobRequest {
    /// Worker identifier (must match the worker that leased the job)
    #[validate(length(min = 1, max = 255, message = "Worker ID must be 1-255 characters"))]
    pub worker_id: String,

    /// Lease fencing token from the claim response.
    #[validate(length(min = 1, max = 255, message = "Lease ID must be 1-255 characters"))]
    pub lease_id: String,
}

/// Request to extend a job lease (heartbeat)
#[derive(Debug, Deserialize, Validate)]
pub struct HeartbeatJobRequest {
    /// Worker identifier (must match the worker that leased the job)
    #[validate(length(min = 1, max = 255, message = "Worker ID must be 1-255 characters"))]
    pub worker_id: String,

    /// New lease duration from now (in seconds). Omitted = the length the lease
    /// was granted with (the claim's `lease_duration_secs`, or the last
    /// heartbeat that named one), else `WORKER_LEASE_DURATION_SECS` (30). It
    /// used to be required, and the Go SDK's `Heartbeat` leaves it out unless
    /// set, so every such heartbeat was a 422.
    #[validate(range(
        min = 5,
        max = 3600,
        message = "Lease duration must be between 5 and 3600 seconds"
    ))]
    pub lease_duration_secs: Option<i64>,

    /// Lease fencing token from the claim response; the renewal succeeds only
    /// if it matches the job's current lease. Required (see
    /// [`CompleteJobRequest::lease_id`]).
    #[validate(length(min = 1, max = 255, message = "Lease ID must be 1-255 characters"))]
    pub lease_id: String,
}

/// Job summary for list responses
#[derive(Debug, Serialize)]
pub struct JobSummary {
    pub id: String,
    pub queue_name: String,
    pub status: String,
    pub priority: i32,
    /// Renamed from retry_count to match frontend expectations
    pub attempt: i32,
    pub max_retries: i32,
    /// From payload.job_type when present (no job_type column).
    pub job_type: String,
    /// Last failure message; DLQ UI reads this (list has no payload/last_error otherwise).
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub scheduled_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

fn job_type_from_payload(payload: &serde_json::Value) -> String {
    payload
        .get("job_type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

impl From<Job> for JobSummary {
    fn from(job: Job) -> Self {
        let job_type = job_type_from_payload(&job.payload);
        Self {
            id: job.id,
            queue_name: job.queue_name,
            status: job.status,
            priority: job.priority,
            attempt: job.retry_count,
            max_retries: job.max_retries,
            job_type,
            last_error: job.last_error,
            created_at: job.created_at,
            scheduled_at: job.scheduled_at,
            started_at: job.started_at,
            completed_at: job.completed_at,
            updated_at: job.updated_at,
        }
    }
}

/// Allowed order_by fields (whitelist to prevent SQL injection)
pub const ALLOWED_ORDER_BY_FIELDS: &[&str] = &[
    "created_at",
    "updated_at",
    "scheduled_at",
    "completed_at",
    "priority",
    "status",
    "queue_name",
    "retry_count",
];

/// Query parameters for listing jobs
///
#[derive(Debug, Deserialize, Default)]
pub struct ListJobsQuery {
    /// Filter by queue name (`queue_name` canonical; `queue` accepted as alias).
    #[serde(alias = "queue")]
    pub queue_name: Option<String>,
    /// Filter by status: one status or a comma-separated list
    /// (`status=failed,deadletter`), case-insensitive. Ignored by `/jobs/dlq`.
    pub status: Option<String>,
    /// Search text, case-insensitive: matches a job whose id starts with it, or
    /// whose `queue_name` or `payload.job_type` contains it. The job type part
    /// looks at the organization's first `MAX_SEARCH_JOB_TYPES` (1000) distinct
    /// job types in sort order, of at most 255 bytes each, through
    /// idx_jobs_org_job_type; it never reads payloads.
    pub q: Option<String>,
    /// Exact `payload.job_type` (at most 255 bytes, so a longer type never
    /// matches).
    pub job_type: Option<String>,
    /// RFC 3339 instant; only jobs created at or after it.
    pub created_after: Option<String>,
    /// RFC 3339 instant; only jobs created before it.
    pub created_before: Option<String>,
    /// Filter by a single tag.
    ///
    /// Matches Postgres `jsonb ? tag` semantics, which works for:
    /// - JSON arrays of strings: `["urgent", "billing"]`
    /// - JSON objects with tag keys: `{ "urgent": true }`
    ///
    /// Note: This is intentionally a simple primitive filter. For complex tag queries,
    /// use multiple requests or build a higher-level index in your app.
    pub tag: Option<String>,
    /// Maximum number of results (default: 50)
    pub limit: Option<i64>,
    /// Offset for pagination
    pub offset: Option<i64>,
    /// Order by field (default: created_at)
    pub order_by: Option<String>,
    /// Order direction (asc/desc, default: desc)
    pub order_dir: Option<String>,
}

impl ListJobsQuery {
    /// The requested sort as `(column, direction)`, both taken from fixed
    /// strings so they can be written into SQL. Omitted (or empty) means
    /// `created_at`, `DESC`. An unknown column or direction is an error: both
    /// parameters were silently ignored before, so a caller asking for
    /// `order_by=priority&order_dir=asc` got newest-first without noticing.
    pub fn order(&self) -> Result<(&'static str, &'static str), String> {
        let column = match self.order_by.as_deref().map(str::trim) {
            None | Some("") => "created_at",
            Some(field) => ALLOWED_ORDER_BY_FIELDS
                .iter()
                .copied()
                .find(|allowed| allowed.eq_ignore_ascii_case(field))
                .ok_or_else(|| {
                    format!(
                        "Invalid order_by '{}': expected one of {}",
                        field,
                        ALLOWED_ORDER_BY_FIELDS.join(", ")
                    )
                })?,
        };
        let direction = match self.order_dir.as_deref().map(str::trim) {
            None | Some("") => "DESC",
            Some(dir) if dir.eq_ignore_ascii_case("desc") => "DESC",
            Some(dir) if dir.eq_ignore_ascii_case("asc") => "ASC",
            Some(dir) => return Err(format!("Invalid order_dir '{}': expected asc or desc", dir)),
        };
        Ok((column, direction))
    }
}

/// Job statistics
#[derive(Debug, Serialize)]
pub struct JobStats {
    pub pending: i64,
    pub scheduled: i64,
    pub processing: i64,
    pub completed: i64,
    pub failed: i64,
    pub deadletter: i64,
    pub cancelled: i64,
    pub total: i64,
}

/// Query parameters for job statistics
#[derive(Debug, Deserialize, Default)]
pub struct JobStatsQuery {
    /// Optional queue filter (`queue_name` canonical; `queue` accepted as alias).
    #[serde(alias = "queue")]
    pub queue_name: Option<String>,
}

/// Default page size of `GET /jobs/{id}/history`.
pub const DEFAULT_JOB_HISTORY_LIMIT: i64 = 100;
/// Largest page of `GET /jobs/{id}/history`.
pub const MAX_JOB_HISTORY_LIMIT: i64 = 500;

/// Query parameters of `GET /jobs/{id}/history`.
#[derive(Debug, Deserialize, Default)]
pub struct JobHistoryQuery {
    /// `asc` (default, oldest event first) or `desc` (newest first). `order`
    /// is accepted as an alias.
    #[serde(alias = "order")]
    pub order_dir: Option<String>,
    /// Events per page (default 100, at most 500).
    pub limit: Option<i64>,
    /// Events to skip.
    pub offset: Option<i64>,
}

impl JobHistoryQuery {
    /// `ASC` unless `desc` was asked for; anything else is an error, as on
    /// `GET /jobs`.
    pub fn direction(&self) -> Result<&'static str, String> {
        match self.order_dir.as_deref().map(str::trim) {
            None | Some("") => Ok("ASC"),
            Some(dir) if dir.eq_ignore_ascii_case("asc") => Ok("ASC"),
            Some(dir) if dir.eq_ignore_ascii_case("desc") => Ok("DESC"),
            Some(dir) => Err(format!("Invalid order_dir '{}': expected asc or desc", dir)),
        }
    }

    /// `(limit, offset)`, bounded like the job lists: the limit to 1-500.
    pub fn page(&self) -> (i64, i64) {
        (
            self.limit
                .unwrap_or(DEFAULT_JOB_HISTORY_LIMIT)
                .clamp(1, MAX_JOB_HISTORY_LIMIT),
            self.offset.unwrap_or(0).max(0),
        )
    }
}

/// Maximum job history details size (64KB)
const MAX_HISTORY_DETAILS_SIZE: usize = 64 * 1024;

/// Job history event
///
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct JobHistory {
    pub id: String,
    pub job_id: String,
    pub event_type: String,
    /// Worker ID (sanitized - no control characters)
    /// Should be sanitized before storage
    pub worker_id: Option<String>,
    /// Event details (max 64KB - truncated if larger)
    /// Size-bounded to prevent large storage
    pub details: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

impl JobHistory {
    /// Sanitize worker_id by removing control characters
    pub fn sanitize_worker_id(worker_id: &str) -> String {
        worker_id
            .chars()
            .filter(|c| !c.is_control() || c.is_whitespace())
            .take(255) // Max 255 chars
            .collect()
    }

    /// Truncate details if too large
    pub fn truncate_details(details: &serde_json::Value) -> serde_json::Value {
        let json_str = serde_json::to_string(details).unwrap_or_default();
        if json_str.len() > MAX_HISTORY_DETAILS_SIZE {
            serde_json::json!({
                "truncated": true,
                "original_size": json_str.len(),
                "message": "Details truncated due to size limit"
            })
        } else {
            details.clone()
        }
    }
}

/// Dead letter queue entry
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct DeadLetterEntry {
    pub id: String,
    pub job_id: String,
    pub organization_id: String,
    pub queue_name: String,
    pub reason: String,
    pub original_payload: serde_json::Value,
    pub error_details: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

/// Request for bulk job enqueue
///
#[derive(Debug, Serialize, Deserialize, Validate)]
pub struct BulkEnqueueRequest {
    /// Queue name for all jobs
    #[validate(length(min = 1, max = 100, message = "Queue name must be 1-100 characters"))]
    #[validate(custom(function = "validate_queue_name_chars"))]
    pub queue_name: String,

    /// Jobs to enqueue (max 100). Items are validated one by one by the
    /// handler (not `nested` here): an invalid item is reported in `failed`
    /// under its index while the valid items are still created.
    #[validate(length(min = 1, max = 100, message = "Must provide 1-100 jobs"))]
    pub jobs: Vec<BulkJobItem>,

    /// Default priority for all jobs
    #[validate(range(
        min = -100,
        max = 100,
        message = "Default priority must be between -100 and 100"
    ))]
    pub default_priority: Option<i32>,

    /// Default max retries for all jobs
    #[validate(range(
        min = 0,
        max = 100,
        message = "Default max retries must be between 0 and 100"
    ))]
    pub default_max_retries: Option<i32>,

    /// Default timeout for all jobs
    #[validate(range(
        min = 1,
        max = 86400,
        message = "Default timeout must be between 1 and 86400 seconds"
    ))]
    pub default_timeout_seconds: Option<i32>,
}

/// Individual job item in bulk enqueue
///
#[derive(Debug, Serialize, Deserialize, Validate)]
pub struct BulkJobItem {
    /// Job payload (required)
    /// Now validated for size (max 1MB)
    #[validate(custom(function = "validate_payload_size"))]
    pub payload: serde_json::Value,

    /// Override priority for this job
    #[validate(range(min = -100, max = 100, message = "Priority must be between -100 and 100"))]
    pub priority: Option<i32>,

    /// Idempotency key for this job
    #[validate(length(max = 255, message = "Idempotency key must be at most 255 characters"))]
    #[validate(custom(function = "validate_no_nul"))]
    pub idempotency_key: Option<String>,

    /// Schedule time for this job
    pub scheduled_at: Option<DateTime<Utc>>,
}

/// Response for bulk job enqueue
#[derive(Debug, Serialize)]
pub struct BulkEnqueueResponse {
    /// Successfully enqueued jobs
    pub succeeded: Vec<BulkJobResult>,
    /// Failed jobs
    pub failed: Vec<BulkJobError>,
    /// Total jobs processed
    pub total: usize,
    /// Count of successfully enqueued
    pub success_count: usize,
    /// Count of failed
    pub failure_count: usize,
}

/// Result for a successfully enqueued job
#[derive(Debug, Serialize)]
pub struct BulkJobResult {
    /// Index in the original request
    pub index: usize,
    /// Job ID
    pub job_id: String,
    /// Whether job was newly created
    pub created: bool,
}

/// Error for a failed job in bulk enqueue
#[derive(Debug, Serialize)]
pub struct BulkJobError {
    /// Index in the original request
    pub index: usize,
    /// Error message
    pub error: String,
}

/// Maximum DLQ retry limit per request
/// Reduced from 1000 to prevent timeout/DoS
pub const MAX_DLQ_RETRY_LIMIT: i64 = 100;

/// Request to retry jobs from dead-letter queue
///
/// Reduced max limit to prevent DoS
#[derive(Debug, Serialize, Deserialize, Validate)]
pub struct RetryDlqRequest {
    /// Specific job IDs to retry (optional)
    pub job_ids: Option<Vec<String>>,

    /// Queue name filter (optional). `queue` is accepted too: unknown fields are
    /// ignored, so a request saying `queue` used to retry jobs of every queue.
    #[serde(alias = "queue")]
    #[validate(length(max = 100, message = "Queue name must be at most 100 characters"))]
    pub queue_name: Option<String>,

    /// Maximum jobs to retry (default: 100, max: 100)
    /// Reduced max from 1000 to 100 to prevent timeout
    #[validate(range(min = 1, max = 100, message = "Limit must be between 1 and 100"))]
    pub limit: Option<i64>,
}

impl RetryDlqRequest {
    /// Get safe limit capped at MAX_DLQ_RETRY_LIMIT
    pub fn safe_limit(&self) -> i64 {
        self.limit.unwrap_or(100).min(MAX_DLQ_RETRY_LIMIT)
    }
}

/// Response for DLQ retry operation
#[derive(Debug, Serialize)]
pub struct RetryDlqResponse {
    /// Jobs successfully retried
    pub retried_count: i64,
    /// Job IDs that were retried
    pub retried_jobs: Vec<String>,
    /// Jobs left in the DLQ because of a plan limit, at most `limit`: those that
    /// did not fit under max_active_jobs, then the steps of failed workflows
    /// that did not fit under max_workflows (each oldest first). They can be
    /// retried once there is room.
    pub skipped_jobs: Vec<String>,
}

/// Maximum jobs to purge per request
pub const MAX_PURGE_DLQ_LIMIT: i64 = 10000;

/// Request to purge dead-letter queue
///
#[derive(Debug, Serialize, Deserialize, Validate)]
pub struct PurgeDlqRequest {
    /// Queue name filter (optional). `queue` is accepted too: unknown fields are
    /// ignored, so a purge saying `queue` used to delete dead-lettered jobs of
    /// every queue.
    #[serde(alias = "queue")]
    #[validate(length(max = 100, message = "Queue name must be at most 100 characters"))]
    pub queue_name: Option<String>,

    /// Only purge jobs older than this (optional)
    pub older_than: Option<DateTime<Utc>>,

    /// Maximum jobs to purge (default: 10000, max: 10000)
    #[validate(range(min = 1, max = 10000, message = "Limit must be between 1 and 10000"))]
    pub limit: Option<i64>,

    /// Confirm purge operation
    pub confirm: bool,
}

/// Response for DLQ purge operation
#[derive(Debug, Serialize)]
pub struct PurgeDlqResponse {
    /// Jobs purged
    pub purged_count: i64,
}

/// Request to boost job priority
#[derive(Debug, Serialize, Deserialize, Validate)]
pub struct BoostPriorityRequest {
    /// New priority (higher = processed first)
    #[validate(range(min = -100, max = 100, message = "Priority must be between -100 and 100"))]
    pub priority: i32,
}

/// Response for priority boost
#[derive(Debug, Serialize)]
pub struct BoostPriorityResponse {
    /// Job ID
    pub job_id: String,
    /// Old priority
    pub old_priority: i32,
    /// New priority
    pub new_priority: i32,
}

/// Paginated response wrapper
#[derive(Debug, Serialize)]
pub struct PaginatedResponse<T> {
    /// Items in current page
    pub items: Vec<T>,
    /// Total count (if available)
    pub total: Option<i64>,
    /// Current page offset
    pub offset: i64,
    /// Page size limit
    pub limit: i64,
    /// Has more pages
    pub has_more: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dlq_requests_accept_queue_as_alias_for_queue_name() {
        let purge: PurgeDlqRequest =
            serde_json::from_str(r#"{"queue": "payments", "confirm": true}"#).unwrap();
        assert_eq!(purge.queue_name.as_deref(), Some("payments"));

        let retry: RetryDlqRequest =
            serde_json::from_str(r#"{"queue": "payments", "limit": 5}"#).unwrap();
        assert_eq!(retry.queue_name.as_deref(), Some("payments"));
    }

    #[test]
    fn test_job_status_display() {
        assert_eq!(JobStatus::Pending.to_string(), "pending");
        assert_eq!(JobStatus::Processing.to_string(), "processing");
        assert_eq!(JobStatus::Deadletter.to_string(), "deadletter");
    }

    #[test]
    fn test_job_status_from_string() {
        assert_eq!(
            JobStatus::try_from("pending".to_string()).unwrap(),
            JobStatus::Pending
        );
        assert_eq!(
            JobStatus::try_from("processing".to_string()).unwrap(),
            JobStatus::Processing
        );
        assert!(JobStatus::try_from("invalid".to_string()).is_err());
    }

    #[test]
    fn test_job_summary_from_job() {
        let now = Utc::now();
        let job = Job {
            id: "test-id".to_string(),
            organization_id: "org-id".to_string(),
            queue_name: "default".to_string(),
            status: "pending".to_string(),
            payload: serde_json::json!({}),
            result: None,
            retry_count: 0,
            max_retries: 3,
            last_error: None,
            created_at: now,
            scheduled_at: None,
            started_at: None,
            completed_at: None,
            expires_at: None,
            priority: 0,
            tags: None,
            timeout_seconds: 300,
            parent_job_id: None,
            completion_webhook: None,
            completion_webhook_secret: None,
            assigned_worker_id: None,
            lease_id: None,
            lease_expires_at: None,
            idempotency_key: None,
            updated_at: now,
            workflow_id: None,
            dependency_mode: None,
            dependencies_met: None,
        };

        let summary = JobSummary::from(job.clone());
        assert_eq!(summary.id, job.id);
        assert_eq!(summary.queue_name, job.queue_name);
        assert_eq!(summary.job_type, "");
    }

    #[test]
    fn test_job_summary_reads_job_type_from_payload() {
        let now = Utc::now();
        let job = Job {
            id: "job_1".to_string(),
            organization_id: "org_1".to_string(),
            queue_name: "emails".to_string(),
            status: "pending".to_string(),
            payload: serde_json::json!({"job_type": "send_email", "to": "a@b.c"}),
            result: None,
            retry_count: 0,
            max_retries: 3,
            last_error: None,
            created_at: now,
            scheduled_at: None,
            started_at: None,
            completed_at: None,
            expires_at: None,
            priority: 0,
            tags: None,
            timeout_seconds: 300,
            parent_job_id: None,
            completion_webhook: None,
            completion_webhook_secret: None,
            assigned_worker_id: None,
            lease_id: None,
            lease_expires_at: None,
            idempotency_key: None,
            updated_at: now,
            workflow_id: None,
            dependency_mode: None,
            dependencies_met: None,
        };
        let summary = JobSummary::from(job);
        assert_eq!(summary.job_type, "send_email");
        assert_eq!(summary.last_error, None);
    }

    #[test]
    fn test_job_summary_copies_last_error() {
        let now = Utc::now();
        let job = Job {
            id: "job_1".to_string(),
            organization_id: "org_1".to_string(),
            queue_name: "emails".to_string(),
            status: "deadletter".to_string(),
            payload: serde_json::json!({"job_type": "send_email"}),
            result: None,
            retry_count: 3,
            max_retries: 3,
            last_error: Some("Connection refused".to_string()),
            created_at: now,
            scheduled_at: None,
            started_at: None,
            completed_at: None,
            expires_at: None,
            priority: 0,
            tags: None,
            timeout_seconds: 300,
            parent_job_id: None,
            completion_webhook: None,
            completion_webhook_secret: None,
            assigned_worker_id: None,
            lease_id: None,
            lease_expires_at: None,
            idempotency_key: None,
            updated_at: now,
            workflow_id: None,
            dependency_mode: None,
            dependencies_met: None,
        };
        let summary = JobSummary::from(job);
        assert_eq!(summary.last_error.as_deref(), Some("Connection refused"));
        assert_eq!(summary.attempt, 3);
    }

    #[test]
    fn test_bulk_enqueue_request_validation() {
        let request = BulkEnqueueRequest {
            queue_name: "test-queue".to_string(),
            jobs: vec![
                BulkJobItem {
                    payload: serde_json::json!({"key": "value1"}),
                    priority: Some(10),
                    idempotency_key: None,
                    scheduled_at: None,
                },
                BulkJobItem {
                    payload: serde_json::json!({"key": "value2"}),
                    priority: None,
                    idempotency_key: Some("idem-key".to_string()),
                    scheduled_at: None,
                },
            ],
            default_priority: Some(5),
            default_max_retries: Some(3),
            default_timeout_seconds: Some(600),
        };

        assert_eq!(request.queue_name, "test-queue");
        assert_eq!(request.jobs.len(), 2);
        assert_eq!(request.jobs[0].priority, Some(10));
        assert_eq!(request.default_priority, Some(5));
    }

    #[test]
    fn test_bulk_enqueue_response_serialization() {
        let response = BulkEnqueueResponse {
            succeeded: vec![
                BulkJobResult {
                    index: 0,
                    job_id: "job-1".to_string(),
                    created: true,
                },
                BulkJobResult {
                    index: 1,
                    job_id: "job-2".to_string(),
                    created: true,
                },
            ],
            failed: vec![BulkJobError {
                index: 2,
                error: "Duplicate key".to_string(),
            }],
            total: 3,
            success_count: 2,
            failure_count: 1,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("job-1"));
        assert!(json.contains("job-2"));
        assert!(json.contains("Duplicate key"));
        assert_eq!(response.success_count, 2);
        assert_eq!(response.failure_count, 1);
    }

    #[test]
    fn test_boost_priority_request() {
        let request = BoostPriorityRequest { priority: 50 };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("50"));
    }

    #[test]
    fn test_boost_priority_response() {
        let response = BoostPriorityResponse {
            job_id: "job-123".to_string(),
            old_priority: 0,
            new_priority: 100,
        };

        assert_eq!(response.old_priority, 0);
        assert_eq!(response.new_priority, 100);
        assert_eq!(response.job_id, "job-123");
    }

    #[test]
    fn test_retry_dlq_request() {
        let request = RetryDlqRequest {
            job_ids: Some(vec!["job-1".to_string(), "job-2".to_string()]),
            queue_name: None,
            limit: Some(50),
        };

        assert_eq!(request.job_ids.as_ref().unwrap().len(), 2);
        assert_eq!(request.limit, Some(50));
    }

    #[test]
    fn test_retry_dlq_response() {
        let response = RetryDlqResponse {
            retried_count: 5,
            retried_jobs: vec!["job-1".to_string(), "job-2".to_string()],
            skipped_jobs: vec![],
        };

        assert_eq!(response.retried_count, 5);
        assert_eq!(response.retried_jobs.len(), 2);
    }

    #[test]
    fn test_purge_dlq_request() {
        let request = PurgeDlqRequest {
            queue_name: Some("failed-queue".to_string()),
            older_than: None,
            limit: Some(1000),
            confirm: true,
        };

        assert!(request.confirm);
        assert_eq!(request.queue_name, Some("failed-queue".to_string()));
        assert_eq!(request.limit, Some(1000));
    }

    #[test]
    fn test_purge_dlq_response() {
        let response = PurgeDlqResponse { purged_count: 42 };
        assert_eq!(response.purged_count, 42);
    }

    #[test]
    fn test_paginated_response() {
        let response: PaginatedResponse<String> = PaginatedResponse {
            items: vec!["item1".to_string(), "item2".to_string()],
            total: Some(100),
            offset: 0,
            limit: 10,
            has_more: true,
        };

        assert_eq!(response.items.len(), 2);
        assert_eq!(response.total, Some(100));
        assert!(response.has_more);
    }

    #[test]
    fn test_job_stats_total_calculation() {
        let stats = JobStats {
            pending: 10,
            scheduled: 5,
            processing: 3,
            completed: 100,
            failed: 2,
            deadletter: 1,
            cancelled: 4,
            total: 125,
        };

        let calculated_total = stats.pending
            + stats.scheduled
            + stats.processing
            + stats.completed
            + stats.failed
            + stats.deadletter
            + stats.cancelled;
        assert_eq!(calculated_total, stats.total);
    }

    #[test]
    fn test_list_jobs_query_accepts_queue_alias() {
        // Canonical OpenAPI name is queue_name; short `queue` is a common client footgun.
        let via_alias: ListJobsQuery =
            serde_json::from_value(serde_json::json!({ "queue": "emails" })).unwrap();
        assert_eq!(via_alias.queue_name.as_deref(), Some("emails"));
        let via_canonical: ListJobsQuery =
            serde_json::from_value(serde_json::json!({ "queue_name": "billing" })).unwrap();
        assert_eq!(via_canonical.queue_name.as_deref(), Some("billing"));
    }

    #[test]
    fn list_order_defaults_and_whitelist() {
        let query = |by: Option<&str>, dir: Option<&str>| ListJobsQuery {
            order_by: by.map(str::to_string),
            order_dir: dir.map(str::to_string),
            ..Default::default()
        };
        assert_eq!(query(None, None).order(), Ok(("created_at", "DESC")));
        assert_eq!(
            query(Some(""), Some("")).order(),
            Ok(("created_at", "DESC"))
        );
        assert_eq!(
            query(Some("Priority"), Some("ASC")).order(),
            Ok(("priority", "ASC"))
        );
        assert_eq!(
            query(Some("completed_at"), Some("desc")).order(),
            Ok(("completed_at", "DESC"))
        );
        assert!(query(Some("payload"), None).order().is_err());
        assert!(query(Some("created_at; DROP TABLE jobs"), None)
            .order()
            .is_err());
        assert!(query(None, Some("sideways")).order().is_err());
    }

    #[test]
    fn blank_idempotency_keys_are_no_key() {
        assert_eq!(normalize_idempotency_key(None), None);
        assert_eq!(normalize_idempotency_key(Some(String::new())), None);
        assert_eq!(normalize_idempotency_key(Some(" \t ".to_string())), None);
        assert_eq!(
            normalize_idempotency_key(Some(" order-1 ".to_string())).as_deref(),
            Some(" order-1 ")
        );
    }

    #[test]
    fn payloads_and_tags_with_nul_are_invalid() {
        assert!(validate_payload_size(&serde_json::json!({"a": ["ok", {"b": "x\u{0}"}]})).is_err());
        assert!(validate_payload_size(&serde_json::json!({"k\u{0}": 1})).is_err());
        // An escaped backslash-u0000 sequence is ordinary text.
        assert!(validate_payload_size(&serde_json::json!({"a": "\\u0000"})).is_ok());
        assert!(validate_tags_size(&serde_json::json!(["fine", "bad\u{0}"])).is_err());
        assert!(validate_tags_size(&serde_json::json!(["customer:42"])).is_ok());
    }

    #[test]
    fn worker_requests_require_lease_id() {
        let missing = serde_json::json!({"worker_id": "w"});
        assert!(serde_json::from_value::<CompleteJobRequest>(missing.clone()).is_err());
        assert!(serde_json::from_value::<HeartbeatJobRequest>(missing).is_err());
        assert!(serde_json::from_value::<FailJobRequest>(
            serde_json::json!({"worker_id": "w", "error": "x"})
        )
        .is_err());
    }

    #[test]
    fn job_history_query_order_and_page() {
        let query = |dir: Option<&str>, limit: Option<i64>, offset: Option<i64>| JobHistoryQuery {
            order_dir: dir.map(str::to_string),
            limit,
            offset,
        };
        assert_eq!(query(None, None, None).direction(), Ok("ASC"));
        assert_eq!(query(Some(" "), None, None).direction(), Ok("ASC"));
        assert_eq!(query(Some("DESC"), None, None).direction(), Ok("DESC"));
        assert!(query(Some("newest"), None, None).direction().is_err());
        assert_eq!(query(None, None, None).page(), (100, 0));
        assert_eq!(query(None, Some(0), Some(-4)).page(), (1, 0));
        assert_eq!(query(None, Some(10_000), Some(7)).page(), (500, 7));

        let via_alias: JobHistoryQuery =
            serde_json::from_value(serde_json::json!({ "order": "desc" })).unwrap();
        assert_eq!(via_alias.direction(), Ok("DESC"));
    }

    #[test]
    fn list_jobs_query_reads_the_search_parameters() {
        let query: ListJobsQuery = serde_json::from_value(serde_json::json!({
            "q": "abc",
            "job_type": "send_email",
            "created_after": "2026-10-01T00:00:00Z",
            "created_before": "2026-10-02T00:00:00Z",
            "status": "failed,deadletter"
        }))
        .unwrap();
        assert_eq!(query.q.as_deref(), Some("abc"));
        assert_eq!(query.job_type.as_deref(), Some("send_email"));
        assert_eq!(query.created_after.as_deref(), Some("2026-10-01T00:00:00Z"));
        assert_eq!(
            query.created_before.as_deref(),
            Some("2026-10-02T00:00:00Z")
        );
        assert_eq!(query.status.as_deref(), Some("failed,deadletter"));
    }

    #[test]
    fn test_job_stats_query_accepts_queue_alias() {
        let via_alias: JobStatsQuery =
            serde_json::from_value(serde_json::json!({ "queue": "emails" })).unwrap();
        assert_eq!(via_alias.queue_name.as_deref(), Some("emails"));
        let via_canonical: JobStatsQuery =
            serde_json::from_value(serde_json::json!({ "queue_name": "billing" })).unwrap();
        assert_eq!(via_canonical.queue_name.as_deref(), Some("billing"));
    }
}
