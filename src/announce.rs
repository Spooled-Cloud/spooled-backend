//! What the outside world is told about jobs and workers.
//!
//! Every change goes through one function here, whoever makes it: REST, gRPC,
//! the scheduler, a workflow. It sends the realtime event (WebSocket and SSE)
//! and the outgoing webhook that belong to the change. Each path used to send
//! its own, and most of them forgot one or both.
//!
//! Call it after the commit, once per change. Nothing here waits or fails.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cache::RedisCache;
use crate::outgoing_webhooks::events;
use crate::outgoing_webhooks::service::OutgoingWebhookService;
use crate::queue::settle::{CompletedJob, FailedJob};
use crate::queue::RequeuedJob;

/// Largest result (bytes of JSON) in a realtime event. Every open stream of the
/// organization gets a copy; a larger one is read with `GET /jobs/{id}`. Webhooks
/// carry it whole.
const MAX_EVENT_RESULT_BYTES: usize = 64 * 1024;

/// Whether `value` takes more than `limit` bytes as JSON, without building the text.
fn is_larger_than(value: &Value, limit: usize) -> bool {
    struct Room(usize);
    impl std::io::Write for Room {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            match self.0.checked_sub(bytes.len()) {
                Some(left) => self.0 = left,
                None => return Err(std::io::ErrorKind::WriteZero.into()),
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Room(limit), value).is_err()
}

/// The realtime events. The variant is the `type` of the message, and
/// [`RealtimeEvent::event_type`] its name in SSE and in `events=`.
///
/// Installed clients know these and no others: a new variant is a new contract
/// with four SDKs, the dashboard and docs/openapi.yaml.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum RealtimeEvent {
    /// A job's status changed, whatever changed it. Only a delayed job that
    /// becomes due is not announced: it counts as pending from its time on.
    JobStatusChange {
        job_id: String,
        queue_name: String,
        old_status: String,
        new_status: String,
        timestamp: DateTime<Utc>,
    },
    JobCreated {
        job_id: String,
        queue_name: String,
        priority: i32,
        timestamp: DateTime<Utc>,
    },
    /// Follows the job's status change to `completed`.
    JobCompleted {
        job_id: String,
        queue_name: String,
        duration_ms: i64,
        timestamp: DateTime<Utc>,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        /// The result is too large for an event ([`MAX_EVENT_RESULT_BYTES`]).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        result_omitted: bool,
    },
    /// An attempt failed. Follows the status change to `scheduled` (it will be
    /// retried) or `deadletter`.
    JobFailed {
        job_id: String,
        queue_name: String,
        error: String,
        retry_count: i32,
        timestamp: DateTime<Utc>,
    },
    /// Only on `/events/queues/{name}`.
    QueueStats {
        queue_name: String,
        pending: i64,
        processing: i64,
        completed: i64,
        failed: i64,
        timestamp: DateTime<Utc>,
    },
    /// A worker's status changed. Not one per heartbeat: a fleet would drown the
    /// job events, and dashboards reload their lists on each.
    WorkerHeartbeat {
        worker_id: String,
        queue_name: String,
        status: String,
        timestamp: DateTime<Utc>,
    },
    WorkerRegistered {
        worker_id: String,
        queue_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hostname: Option<String>,
        timestamp: DateTime<Utc>,
    },
    WorkerDeregistered {
        worker_id: String,
        queue_name: String,
        timestamp: DateTime<Utc>,
    },
    /// Only on `/events`, every 10 seconds.
    SystemHealth {
        database: bool,
        redis: bool,
        timestamp: DateTime<Utc>,
    },
    /// Only on a WebSocket: after connecting, every 30 seconds, and as the
    /// answer to a `Ping`.
    Ping { timestamp: DateTime<Utc> },
    Error {
        message: String,
        timestamp: DateTime<Utc>,
    },
}

impl RealtimeEvent {
    pub fn queue_name(&self) -> Option<&str> {
        match self {
            Self::JobStatusChange { queue_name, .. }
            | Self::JobCreated { queue_name, .. }
            | Self::JobCompleted { queue_name, .. }
            | Self::JobFailed { queue_name, .. }
            | Self::QueueStats { queue_name, .. }
            | Self::WorkerHeartbeat { queue_name, .. }
            | Self::WorkerRegistered { queue_name, .. }
            | Self::WorkerDeregistered { queue_name, .. } => Some(queue_name),
            Self::SystemHealth { .. } | Self::Ping { .. } | Self::Error { .. } => None,
        }
    }

    pub fn job_id(&self) -> Option<&str> {
        match self {
            Self::JobStatusChange { job_id, .. }
            | Self::JobCreated { job_id, .. }
            | Self::JobCompleted { job_id, .. }
            | Self::JobFailed { job_id, .. } => Some(job_id),
            _ => None,
        }
    }

    pub fn worker_id(&self) -> Option<&str> {
        match self {
            Self::WorkerHeartbeat { worker_id, .. }
            | Self::WorkerRegistered { worker_id, .. }
            | Self::WorkerDeregistered { worker_id, .. } => Some(worker_id),
            _ => None,
        }
    }

    /// The name in SSE (`event:`) and in `events=`.
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::JobStatusChange { .. } => "job.status",
            Self::JobCreated { .. } => "job.created",
            Self::JobCompleted { .. } => "job.completed",
            Self::JobFailed { .. } => "job.failed",
            Self::QueueStats { .. } => "queue.stats",
            Self::WorkerHeartbeat { .. } => "worker.heartbeat",
            Self::WorkerRegistered { .. } => "worker.registered",
            Self::WorkerDeregistered { .. } => "worker.deregistered",
            Self::SystemHealth { .. } => "system.health",
            Self::Ping { .. } => "ping",
            Self::Error { .. } => "error",
        }
    }
}

/// The Redis channel that carries an organization's realtime events.
pub fn events_channel(org_id: &str) -> String {
    format!("org:{org_id}:events")
}

/// What made a job, other than a request for that one job.
#[derive(Debug, Clone, Copy)]
pub enum JobSource<'a> {
    Request,
    Workflow(&'a str),
    /// A schedule that was due.
    Cron(&'a str),
    /// A schedule somebody triggered.
    ScheduleTrigger(&'a str),
    IncomingWebhook,
}

/// A job that has just been created.
#[derive(Debug, Clone, Copy)]
pub struct NewJob<'a> {
    pub id: &'a str,
    pub queue_name: &'a str,
    pub priority: i32,
    pub status: &'a str,
}

/// A job that was waiting and changed its status without a worker.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChangedJob {
    pub id: String,
    pub queue_name: String,
    /// The status it left.
    pub old_status: String,
    #[sqlx(default)]
    pub workflow_id: Option<String>,
}

/// The `reason` of a step that was cancelled with its workflow.
pub const REASON_WORKFLOW_CANCELLED: &str = "workflow_cancelled";

/// Sends the events. Cheap to clone.
#[derive(Clone)]
pub struct Announcer {
    cache: Option<RedisCache>,
    webhooks: Arc<OutgoingWebhookService>,
}

impl Announcer {
    pub fn new(cache: Option<RedisCache>, webhooks: Arc<OutgoingWebhookService>) -> Self {
        Self { cache, webhooks }
    }

    pub fn webhooks(&self) -> &Arc<OutgoingWebhookService> {
        &self.webhooks
    }

    /// For many jobs at once: an announcer that keeps the webhook events until
    /// [`OutgoingWebhookService::queue_held`].
    pub fn holding(&self) -> Self {
        Self {
            cache: self.cache.clone(),
            webhooks: Arc::new(self.webhooks.holding()),
        }
    }

    pub fn job_created(&self, org_id: &str, job: NewJob<'_>, source: JobSource<'_>) {
        self.publish(
            org_id,
            RealtimeEvent::JobCreated {
                job_id: job.id.to_string(),
                queue_name: job.queue_name.to_string(),
                priority: job.priority,
                timestamp: Utc::now(),
            },
        );
        let mut data = json!({
            "job_id": job.id,
            "queue_name": job.queue_name,
            "priority": job.priority,
            "status": job.status,
        });
        match source {
            JobSource::Request => {}
            JobSource::Workflow(id) => data["workflow_id"] = id.into(),
            JobSource::Cron(id) => {
                data["source"] = "cron".into();
                data["schedule_id"] = id.into();
            }
            JobSource::ScheduleTrigger(id) => {
                data["source"] = "schedule_trigger".into();
                data["schedule_id"] = id.into();
            }
            JobSource::IncomingWebhook => data["source"] = "incoming_webhook".into(),
        }
        self.webhook(org_id, "job.created", job.id, data);
    }

    /// A worker got the job.
    pub fn job_started(&self, org_id: &str, job_id: &str, queue_name: &str, worker_id: &str) {
        self.job_status(org_id, job_id, queue_name, "pending", "processing");
        let data = json!({
            "job_id": job_id,
            "queue_name": queue_name,
            "worker_id": worker_id,
        });
        self.webhook(org_id, "job.started", job_id, data);
    }

    pub fn job_completed(&self, org_id: &str, job_id: &str, job: CompletedJob) {
        self.job_status(org_id, job_id, &job.queue_name, "processing", "completed");
        let data = json!({
            "job_id": job_id,
            "queue_name": job.queue_name,
            "status": "completed",
            "result": job.result,
        });
        let result_omitted = job
            .result
            .as_ref()
            .is_some_and(|result| is_larger_than(result, MAX_EVENT_RESULT_BYTES));
        self.publish(
            org_id,
            RealtimeEvent::JobCompleted {
                job_id: job_id.to_string(),
                queue_name: job.queue_name,
                duration_ms: job.duration_ms.unwrap_or(0).max(0),
                timestamp: Utc::now(),
                result: job.result.filter(|_| !result_omitted),
                result_omitted,
            },
        );
        self.webhook(org_id, "job.completed", job_id, data.clone());
        self.completion_webhook(
            org_id,
            "job.completed",
            data,
            job.completion_webhook,
            job.completion_webhook_secret,
        );
    }

    /// An attempt failed: `job.status` says whether it will be retried. The
    /// webhooks hear only of a job that is dead-lettered, or cancelled with its
    /// workflow.
    pub fn job_failed(
        &self,
        org_id: &str,
        job_id: &str,
        old_status: &str,
        job: FailedJob,
        error: &str,
    ) {
        self.job_status(org_id, job_id, &job.queue_name, old_status, &job.status);
        self.publish(
            org_id,
            RealtimeEvent::JobFailed {
                job_id: job_id.to_string(),
                queue_name: job.queue_name.clone(),
                error: error.to_string(),
                retry_count: job.retry_count,
                timestamp: Utc::now(),
            },
        );
        if job.will_retry() {
            return;
        }
        if !job.is_dead_lettered() {
            let step = ChangedJob {
                id: job_id.to_string(),
                queue_name: job.queue_name,
                old_status: old_status.to_string(),
                workflow_id: job.workflow_id,
            };
            self.cancelled_webhook(org_id, &step, Some(REASON_WORKFLOW_CANCELLED));
            return;
        }
        let data = json!({
            "job_id": job_id,
            "queue_name": job.queue_name,
            "status": job.status,
            "error": error,
        });
        self.webhook(org_id, events::JOB_FAILED, job_id, data.clone());
        self.completion_webhook(
            org_id,
            events::JOB_FAILED,
            data,
            job.completion_webhook,
            job.completion_webhook_secret,
        );
    }

    /// A job lost its worker without a report from it (the lease ran out, the
    /// worker went away, or gave it back) and waits again, or was cancelled with
    /// its workflow.
    pub fn job_released(&self, job: &RequeuedJob) {
        if job.status == "cancelled" {
            let step = ChangedJob {
                id: job.id.clone(),
                queue_name: job.queue_name.clone(),
                old_status: "processing".to_string(),
                workflow_id: job.workflow_id.clone(),
            };
            self.job_cancelled(&job.organization_id, &step, Some(REASON_WORKFLOW_CANCELLED));
            return;
        }
        self.job_status(
            &job.organization_id,
            &job.id,
            &job.queue_name,
            "processing",
            &job.status,
        );
    }

    /// `reason` is why the server cancelled it; `None` when somebody asked for it.
    pub fn job_cancelled(&self, org_id: &str, job: &ChangedJob, reason: Option<&str>) {
        self.job_status(
            org_id,
            &job.id,
            &job.queue_name,
            &job.old_status,
            "cancelled",
        );
        self.cancelled_webhook(org_id, job, reason);
    }

    fn cancelled_webhook(&self, org_id: &str, job: &ChangedJob, reason: Option<&str>) {
        let mut data = json!({
            "job_id": job.id,
            "queue_name": job.queue_name,
            "status": "cancelled",
            "old_status": job.old_status,
        });
        if let Some(reason) = reason {
            data["reason"] = reason.into();
        }
        if let Some(workflow_id) = &job.workflow_id {
            data["workflow_id"] = workflow_id.as_str().into();
        }
        self.webhook(org_id, "job.cancelled", &job.id, data);
    }

    /// Back into the queue by a request; `source` is one of the
    /// `RETRY_SOURCE_*` names. `new_status` is `pending`, or `scheduled` for a
    /// step that was planned for later.
    pub fn job_retried(&self, org_id: &str, job: &ChangedJob, new_status: &str, source: &str) {
        self.job_status(
            org_id,
            &job.id,
            &job.queue_name,
            &job.old_status,
            new_status,
        );
        let mut data = events::job_retried_payload(
            &job.id,
            &job.queue_name,
            &job.old_status,
            source,
            job.workflow_id.as_deref(),
        );
        data["status"] = new_status.into();
        self.webhook(org_id, events::JOB_RETRIED, &job.id, data);
    }

    pub fn worker_registered(
        &self,
        org_id: &str,
        worker_id: &str,
        queue_name: &str,
        hostname: &str,
    ) {
        self.publish(
            org_id,
            RealtimeEvent::WorkerRegistered {
                worker_id: worker_id.to_string(),
                queue_name: queue_name.to_string(),
                hostname: Some(hostname.to_string()),
                timestamp: Utc::now(),
            },
        );
        let data = json!({
            "worker_id": worker_id,
            "queue_name": queue_name,
            "hostname": hostname,
        });
        self.webhook(org_id, "worker.registered", worker_id, data);
    }

    /// The status of a worker, when it is not what it was.
    pub fn worker_status(&self, org_id: &str, worker_id: &str, queue_name: &str, status: &str) {
        self.publish(
            org_id,
            RealtimeEvent::WorkerHeartbeat {
                worker_id: worker_id.to_string(),
                queue_name: queue_name.to_string(),
                status: status.to_string(),
                timestamp: Utc::now(),
            },
        );
    }

    pub fn worker_deregistered(&self, org_id: &str, worker_id: &str, queue_name: &str) {
        self.publish(
            org_id,
            RealtimeEvent::WorkerDeregistered {
                worker_id: worker_id.to_string(),
                queue_name: queue_name.to_string(),
                timestamp: Utc::now(),
            },
        );
        let data = json!({ "worker_id": worker_id, "queue_name": queue_name });
        self.webhook(org_id, "worker.deregistered", worker_id, data);
    }

    fn job_status(&self, org_id: &str, job_id: &str, queue_name: &str, old: &str, new: &str) {
        self.publish(
            org_id,
            RealtimeEvent::JobStatusChange {
                job_id: job_id.to_string(),
                queue_name: queue_name.to_string(),
                old_status: old.to_string(),
                new_status: new.to_string(),
                timestamp: Utc::now(),
            },
        );
    }

    fn publish(&self, org_id: &str, event: RealtimeEvent) {
        let Some(cache) = &self.cache else {
            return;
        };
        if let Ok(message) = serde_json::to_string(&event) {
            cache.publish_later(events_channel(org_id), message);
        }
    }

    /// The webhook of one job, set when it was created.
    fn completion_webhook(
        &self,
        org_id: &str,
        event: &str,
        data: Value,
        url: Option<String>,
        secret: Option<String>,
    ) {
        if let Some(url) = url.filter(|url| !url.is_empty()) {
            let secret = secret.filter(|secret| !secret.is_empty());
            self.webhooks
                .spawn_completion(org_id, url, event.to_string(), data, secret);
        }
    }

    fn webhook(&self, org_id: &str, event: &str, resource_id: &str, data: Value) {
        self.webhooks.spawn_dispatch(
            org_id.to_string(),
            event.to_string(),
            resource_id.to_string(),
            data,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_of_a_result_is_the_size_of_its_json() {
        let value = json!({"a": "é\n", "b": [1, 2]});
        let bytes = value.to_string().len();
        assert!(!is_larger_than(&value, bytes));
        assert!(is_larger_than(&value, bytes - 1));
    }

    /// The wire format, which installed clients depend on: `type` is the name of
    /// the variant, `data` its fields, and every event has a `timestamp`.
    #[test]
    fn the_messages_are_those_the_clients_know() {
        let timestamp = Utc::now();
        let (job_id, queue_name, worker_id) = ("j".to_string(), "q".to_string(), "w".to_string());
        let events = [
            (
                RealtimeEvent::JobStatusChange {
                    job_id: job_id.clone(),
                    queue_name: queue_name.clone(),
                    old_status: "pending".to_string(),
                    new_status: "processing".to_string(),
                    timestamp,
                },
                "JobStatusChange",
                json!({"job_id": "j", "queue_name": "q", "old_status": "pending", "new_status": "processing"}),
            ),
            (
                RealtimeEvent::JobCreated {
                    job_id: job_id.clone(),
                    queue_name: queue_name.clone(),
                    priority: 7,
                    timestamp,
                },
                "JobCreated",
                json!({"job_id": "j", "queue_name": "q", "priority": 7}),
            ),
            (
                RealtimeEvent::JobCompleted {
                    job_id: job_id.clone(),
                    queue_name: queue_name.clone(),
                    duration_ms: 5,
                    timestamp,
                    result: Some(json!({"a": 1})),
                    result_omitted: false,
                },
                "JobCompleted",
                json!({"job_id": "j", "queue_name": "q", "duration_ms": 5, "result": {"a": 1}}),
            ),
            (
                RealtimeEvent::JobFailed {
                    job_id,
                    queue_name: queue_name.clone(),
                    error: "no".to_string(),
                    retry_count: 1,
                    timestamp,
                },
                "JobFailed",
                json!({"job_id": "j", "queue_name": "q", "error": "no", "retry_count": 1}),
            ),
            (
                RealtimeEvent::WorkerHeartbeat {
                    worker_id: worker_id.clone(),
                    queue_name: queue_name.clone(),
                    status: "offline".to_string(),
                    timestamp,
                },
                "WorkerHeartbeat",
                json!({"worker_id": "w", "queue_name": "q", "status": "offline"}),
            ),
            (
                RealtimeEvent::WorkerRegistered {
                    worker_id: worker_id.clone(),
                    queue_name: queue_name.clone(),
                    hostname: Some("h".to_string()),
                    timestamp,
                },
                "WorkerRegistered",
                json!({"worker_id": "w", "queue_name": "q", "hostname": "h"}),
            ),
            (
                RealtimeEvent::WorkerDeregistered {
                    worker_id,
                    queue_name,
                    timestamp,
                },
                "WorkerDeregistered",
                json!({"worker_id": "w", "queue_name": "q"}),
            ),
        ];
        for (event, name, mut data) in events {
            data["timestamp"] = serde_json::to_value(timestamp).unwrap();
            let sent = serde_json::to_value(&event).unwrap();
            assert_eq!(sent, json!({"type": name, "data": data}));
            assert!(serde_json::from_value::<RealtimeEvent>(sent).is_ok());
        }
    }
}
