#![cfg(feature = "docker-tests")]
//! What a realtime client can rely on: which events there are and that every
//! path sends them, which ones a filter lets through, that none is lost after
//! the connection is answered, and how a stream ends.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use axum::Router;
use futures::StreamExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};

use spooled_backend::api::{router, AppState};
use spooled_backend::cache::RedisCache;
use spooled_backend::config::{Environment, RedisSettings, Settings};
use spooled_backend::db::Database;
use spooled_backend::grpc::proto::process_request::Request as Op;
use spooled_backend::grpc::proto::queue_service_client::QueueServiceClient;
use spooled_backend::grpc::proto::queue_service_server::QueueServiceServer;
use spooled_backend::grpc::proto::worker_service_client::WorkerServiceClient;
use spooled_backend::grpc::proto::worker_service_server::WorkerServiceServer;
use spooled_backend::grpc::proto::{
    CompleteRequest, DequeueRequest, DeregisterRequest, EnqueueRequest, FailRequest,
    HeartbeatRequest, ProcessRequest, RegisterWorkerRequest, StreamJobsRequest,
};
use spooled_backend::grpc::services::{QueueServiceImpl, WorkerServiceImpl};
use spooled_backend::observability::Metrics;
use spooled_backend::scheduler::Scheduler;
use spooled_backend::security::url_validator::set_url_policy_environment;
use spooled_backend::shutdown::Shutdown;

use common::{TestDatabase, TestRedis};

/// Long enough for a loaded machine; only a failing test waits for it.
const PATIENCE: Duration = Duration::from_secs(20);

/// The API, its database and one organization.
struct Server {
    db: TestDatabase,
    _redis: TestRedis,
    cache: RedisCache,
    state: AppState,
    addr: SocketAddr,
    org_id: String,
    key: String,
}

impl Server {
    async fn start() -> Self {
        let redis = TestRedis::new().await;
        let url = redis.url.clone();
        Self::with_redis(redis, &url).await
    }

    /// The server reaches Redis through `url`, the test directly.
    async fn with_redis(redis: TestRedis, url: &str) -> Self {
        let db = TestDatabase::new().await;
        set_url_policy_environment(&Environment::Development);
        let state = AppState::new(
            Database::from_pool(Arc::clone(&db.pool)),
            Some(connect(url).await),
            Metrics::new(),
            Settings::load_for_testing(),
        );
        let addr = serve(router(state.clone())).await;
        let org_id = seed_org(db.pool()).await;
        let key = seed_key(db.pool(), &org_id, &[]).await;
        Self {
            cache: connect(&redis.url).await,
            db,
            _redis: redis,
            state,
            addr,
            org_id,
            key,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let method = method.parse().unwrap();
        let response = reqwest::Client::new()
            .request(method, format!("http://{}/api/v1{path}", self.addr))
            .bearer_auth(&self.key)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
        answer
    }

    async fn enqueue(&self, queue: &str, extra: Value) -> String {
        let mut body = json!({"queue_name": queue, "payload": {}});
        for (name, value) in extra.as_object().unwrap() {
            body[name] = value.clone();
        }
        let job = self.ok("POST", "/jobs", body).await;
        job["id"].as_str().unwrap().to_string()
    }

    /// Claim the only job of the queue; its lease id.
    async fn claim(&self, queue: &str) -> String {
        let body = json!({"queue_name": queue, "worker_id": "w"});
        let claimed = self.ok("POST", "/jobs/claim", body).await;
        let lease = &claimed["jobs"][0]["lease_id"];
        lease.as_str().expect("a claimed job").to_string()
    }

    fn scheduler(&self) -> Scheduler {
        Scheduler::new(
            Arc::clone(&self.db.pool),
            self.state.cache.clone().map(Arc::new),
            Arc::clone(&self.state.metrics),
            Arc::clone(&self.state.outgoing_webhooks),
        )
    }

    /// Both gRPC services, on a port of their own.
    async fn grpc(&self) -> tonic::transport::Channel {
        let settings = Settings::load_for_testing();
        let queues = QueueServiceImpl::new(
            Arc::clone(&self.db.pool),
            Arc::clone(&self.state.metrics),
            self.state.cache.clone(),
            Arc::clone(&self.state.outgoing_webhooks),
            settings.queue.clone(),
            false,
            settings.worker.clone(),
        );
        let workers = WorkerServiceImpl::new(
            Arc::clone(&self.db.pool),
            Arc::clone(&self.state.metrics),
            self.state.cache.clone(),
            Arc::clone(&self.state.outgoing_webhooks),
            false,
            settings.worker.clone(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(QueueServiceServer::new(queues))
                .add_service(WorkerServiceServer::new(workers))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        channel(addr.port()).await
    }

    /// What the organization's channel carries from now on.
    async fn listen(&self) -> Events {
        let pubsub = self.cache.subscribe(&self.channel()).await.unwrap();
        Events {
            messages: pubsub.into_on_message(),
            seen: Vec::new(),
        }
    }

    fn channel(&self) -> String {
        format!("org:{}:events", self.org_id)
    }

    async fn publish(&self, queue: &str, job_id: &str) {
        let event = json!({"type": "JobCreated", "data": {
            "job_id": job_id, "queue_name": queue, "priority": 0,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        }});
        self.cache
            .publish(&self.channel(), &event.to_string())
            .await
            .unwrap();
    }

    /// The deliveries of one webhook event, once there are `count`.
    async fn webhooks(&self, event: &str, count: usize) -> Vec<Value> {
        let started = Instant::now();
        loop {
            let sent: Vec<Value> = sqlx::query_scalar(
                "SELECT d.payload->'data' FROM outgoing_webhook_deliveries d \
                 JOIN outgoing_webhooks w ON w.id = d.webhook_id \
                 WHERE w.organization_id = $1 AND d.event = $2",
            )
            .bind(&self.org_id)
            .bind(event)
            .fetch_all(self.db.pool())
            .await
            .unwrap();
            if sent.len() >= count {
                return sent;
            }
            assert!(started.elapsed() < PATIENCE, "{event}: {sent:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Record the deliveries of these events. Nobody has to answer them.
    async fn hook(&self, events: &[&str]) {
        sqlx::query(
            "INSERT INTO outgoing_webhooks (organization_id, name, url, events) \
             VALUES ($1, 'contract', 'http://127.0.0.1:9/', $2)",
        )
        .bind(&self.org_id)
        .bind(events.iter().map(|e| e.to_string()).collect::<Vec<_>>())
        .execute(self.db.pool())
        .await
        .unwrap();
    }
}

async fn connect(url: &str) -> RedisCache {
    let settings = RedisSettings {
        url: url.to_string(),
        pool_size: 4,
    };
    RedisCache::connect(&settings).await.expect("connect redis")
}

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

async fn channel(port: u16) -> tonic::transport::Channel {
    tonic::transport::Endpoint::new(format!("http://127.0.0.1:{port}"))
        .unwrap()
        .connect()
        .await
        .unwrap()
}

async fn seed_org(pool: &PgPool) -> String {
    let org_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at, settings, created_at, updated_at) \
         VALUES ($1, 'contract', $1, 'enterprise', $1 || '@example.com', NOW(), '{\"webhook_token\": \"hook-token\"}'::JSONB, NOW(), NOW())",
    )
    .bind(&org_id)
    .execute(pool)
    .await
    .expect("seed organization");
    org_id
}

async fn seed_key(pool: &PgPool, org_id: &str, queues: &[&str]) -> String {
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues, is_active, created_at) \
         VALUES ($1, $2, $3, $4, $5, 'contract', $6, TRUE, NOW())",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(org_id)
    .bind(bcrypt::hash(&key, 4).expect("hash key"))
    .bind(key.chars().take(8).collect::<String>())
    .bind(spooled_backend::models::api_key_lookup_hash(&key))
    .bind(queues.iter().map(|q| q.to_string()).collect::<Vec<_>>())
    .execute(pool)
    .await
    .expect("seed key");
    key
}

async fn sql(pool: &PgPool, statement: &'static str, id: &str) {
    sqlx::query(statement).bind(id).execute(pool).await.unwrap();
}

fn authorized<T>(key: &str, body: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(body);
    let key = key.parse().unwrap();
    request.metadata_mut().insert("x-api-key", key);
    request
}

/// The events of one organization, in their short form.
struct Events {
    messages: redis::aio::PubSubStream,
    seen: Vec<Value>,
}

impl Events {
    /// The next `count` events about `id`, as `created`, `pending>processing`,
    /// `completed`, `failed`, `registered`, ... Others may come in between.
    async fn of(&mut self, id: &str, count: usize) -> Vec<String> {
        let about = |event: &Value| {
            let data = &event["data"];
            data["job_id"] == id || data["worker_id"] == id
        };
        let mut found = Vec::new();
        let wait = tokio::time::sleep(PATIENCE);
        tokio::pin!(wait);
        loop {
            while let Some(at) = self.seen.iter().position(about) {
                found.push(short(&self.seen.remove(at)));
                if found.len() == count {
                    return found;
                }
            }
            tokio::select! {
                message = self.messages.next() => {
                    let text: String = message.unwrap().get_payload().unwrap();
                    self.seen.push(serde_json::from_str(&text).unwrap());
                }
                _ = &mut wait => panic!("{count} events expected about {id}, got {found:?}"),
            }
        }
    }

    /// Nothing more about anything, for a moment.
    async fn quiet(&mut self) {
        let more = tokio::time::timeout(Duration::from_millis(500), self.messages.next()).await;
        if let Ok(Some(message)) = more {
            panic!("unexpected: {}", message.get_payload::<String>().unwrap());
        }
        assert!(self.seen.is_empty(), "unexpected: {:?}", self.seen);
    }
}

fn short(event: &Value) -> String {
    let data = &event["data"];
    assert!(data["timestamp"].is_string(), "{event}");
    assert!(data["queue_name"].is_string(), "{event}");
    match event["type"].as_str().unwrap() {
        "JobStatusChange" => format!(
            "{}>{}",
            data["old_status"].as_str().unwrap(),
            data["new_status"].as_str().unwrap()
        ),
        "JobCreated" => "created".into(),
        "JobCompleted" => "completed".into(),
        "JobFailed" => format!("failed {}", data["retry_count"]),
        "WorkerRegistered" => "registered".into(),
        "WorkerDeregistered" => "deregistered".into(),
        "WorkerHeartbeat" => format!("is {}", data["status"].as_str().unwrap()),
        other => other.to_string(),
    }
}

// ---- which events there are ----

const RUNS: [&str; 4] = [
    "created",
    "pending>processing",
    "processing>completed",
    "completed",
];
const RETRIES: [&str; 4] = [
    "created",
    "pending>processing",
    "processing>scheduled",
    "failed 1",
];
const DIES: [&str; 4] = [
    "created",
    "pending>processing",
    "processing>deadletter",
    "failed 0",
];

#[tokio::test]
async fn a_job_over_rest_is_announced_at_every_step() {
    let server = Server::start().await;
    let mut events = server.listen().await;

    let id = server.enqueue("runs", json!({})).await;
    let lease = server.claim("runs").await;
    let done = json!({"worker_id": "w", "lease_id": lease, "result": {"n": 1}});
    server
        .ok("POST", &format!("/jobs/{id}/complete"), done)
        .await;
    assert_eq!(events.of(&id, 4).await, RUNS);

    for (retries, expected) in [(3, RETRIES), (0, DIES)] {
        let queue = format!("fails-{retries}");
        let id = server
            .enqueue(&queue, json!({"max_retries": retries}))
            .await;
        let lease = server.claim(&queue).await;
        let failed = json!({"worker_id": "w", "lease_id": lease, "error": "no"});
        server.ok("POST", &format!("/jobs/{id}/fail"), failed).await;
        assert_eq!(events.of(&id, 4).await, expected);
    }
    events.quiet().await;
}

#[tokio::test]
async fn a_job_over_grpc_is_announced_at_every_step() {
    let server = Server::start().await;
    let mut events = server.listen().await;
    let mut client = QueueServiceClient::new(server.grpc().await);
    let key = server.key.as_str();
    let enqueue = |queue: &str| EnqueueRequest {
        queue_name: queue.to_string(),
        payload: Some(prost_types::Struct::default()),
        ..Default::default()
    };
    let claim = |queue: &str| DequeueRequest {
        queue_name: queue.to_string(),
        worker_id: "w".to_string(),
        batch_size: 1,
        ..Default::default()
    };
    let complete = |job_id: &str, lease_id: &str| CompleteRequest {
        job_id: job_id.to_string(),
        worker_id: "w".to_string(),
        lease_id: lease_id.to_string(),
        ..Default::default()
    };
    let fail = |job_id: &str, lease_id: &str, retry: bool| FailRequest {
        job_id: job_id.to_string(),
        worker_id: "w".to_string(),
        lease_id: lease_id.to_string(),
        error: "no".to_string(),
        retry: Some(retry),
    };

    // One call per step.
    for (queue, expected) in [("runs", RUNS), ("retries", RETRIES), ("dies", DIES)] {
        let created = client.enqueue(authorized(key, enqueue(queue))).await;
        let id = created.unwrap().into_inner().job_id;
        let claimed = client.dequeue(authorized(key, claim(queue))).await;
        let lease = claimed.unwrap().into_inner().jobs[0].lease_id.clone();
        if queue == "runs" {
            let done = complete(&id, &lease);
            client.complete(authorized(key, done)).await.unwrap();
        } else {
            let failed = fail(&id, &lease, queue == "retries");
            client.fail(authorized(key, failed)).await.unwrap();
        }
        assert_eq!(events.of(&id, 4).await, expected, "{queue}");
    }

    // The stream of jobs.
    let created = client.enqueue(authorized(key, enqueue("stream"))).await;
    let id = created.unwrap().into_inner().job_id;
    let stream = StreamJobsRequest {
        queue_name: "stream".to_string(),
        worker_id: "w".to_string(),
        lease_duration_secs: 60,
    };
    let mut jobs = client
        .stream_jobs(authorized(key, stream))
        .await
        .unwrap()
        .into_inner();
    let job = jobs.next().await.unwrap().unwrap();
    let done = complete(&id, &job.lease_id);
    client.complete(authorized(key, done)).await.unwrap();
    assert_eq!(events.of(&id, 4).await, RUNS, "StreamJobs");
    drop(jobs);

    // Everything in one stream.
    for (queue, expected) in [("both-ways", RUNS), ("both-ways-fail", DIES)] {
        let created = client.enqueue(authorized(key, enqueue(queue))).await;
        let id = created.unwrap().into_inner().job_id;
        let (ops, requests) = tokio::sync::mpsc::channel(4);
        let requests = tokio_stream::wrappers::ReceiverStream::new(requests);
        let op = |op: Op| ProcessRequest { request: Some(op) };
        ops.send(op(Op::Dequeue(claim(queue)))).await.unwrap();
        let mut answers = client
            .process_jobs(authorized(key, requests))
            .await
            .unwrap()
            .into_inner();
        let answer = answers.next().await.unwrap().unwrap().response.unwrap();
        let spooled_backend::grpc::proto::process_response::Response::Job(job) = answer else {
            panic!("{answer:?}");
        };
        let settle = if queue == "both-ways" {
            Op::Complete(complete(&id, &job.lease_id))
        } else {
            Op::Fail(fail(&id, &job.lease_id, false))
        };
        ops.send(op(settle)).await.unwrap();
        answers.next().await.unwrap().unwrap();
        assert_eq!(events.of(&id, 4).await, expected, "ProcessJobs {queue}");
    }
    events.quiet().await;
}

#[tokio::test]
async fn jobs_that_no_request_made_directly_are_announced() {
    let server = Server::start().await;
    let mut events = server.listen().await;

    // A schedule that somebody triggers, and one that is due.
    let schedule = json!({"name": "s", "queue_name": "cron", "cron_expression": "0 0 1 1 *",
        "payload_template": {}});
    let schedule = server.ok("POST", "/schedules", schedule).await;
    let schedule = schedule["id"].as_str().unwrap().to_string();
    let triggered = server
        .ok("POST", &format!("/schedules/{schedule}/trigger"), json!({}))
        .await;
    let id = triggered["job_id"].as_str().unwrap();
    assert_eq!(events.of(id, 1).await, ["created"]);
    let due = "UPDATE schedules SET next_run_at = NOW() - INTERVAL '1 second' WHERE id = $1";
    sql(server.db.pool(), due, &schedule).await;
    server.scheduler().process_cron_schedules().await.unwrap();
    let id: String = sqlx::query_scalar(
        "SELECT id FROM jobs WHERE queue_name = 'cron' ORDER BY created_at DESC, id LIMIT 1",
    )
    .fetch_one(server.db.pool())
    .await
    .unwrap();
    assert_eq!(events.of(&id, 1).await, ["created"]);

    // An inbound webhook.
    let hooked: Value = reqwest::Client::new()
        .post(format!(
            "http://{}/api/v1/webhooks/{}/custom",
            server.addr, server.org_id
        ))
        .header("X-Webhook-Token", "hook-token")
        .json(&json!({"queue_name": "hooked", "payload": {}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = hooked["job_id"].as_str().expect("a job");
    assert_eq!(events.of(id, 1).await, ["created"]);

    // A bulk enqueue.
    let bulk = json!({"queue_name": "bulk", "jobs": [{"payload": {}}, {"payload": {}}]});
    let made = server.ok("POST", "/jobs/bulk", bulk).await;
    for job in made["succeeded"].as_array().unwrap() {
        let id = job["job_id"].as_str().unwrap();
        assert_eq!(events.of(id, 1).await, ["created"]);
    }
    events.quiet().await;
}

/// A workflow of two steps: `first` in queue `one`, `second` waits for it in `two`.
async fn workflow(server: &Server) -> (String, String, String) {
    let made = server
        .ok(
            "POST",
            "/workflows",
            json!({"name": "wf", "jobs": [
                {"key": "first", "queue_name": "one", "payload": {}, "max_retries": 0},
                {"key": "second", "queue_name": "two", "payload": {}, "depends_on": ["first"]},
            ]}),
        )
        .await;
    let step = |key: &str| {
        let steps = made["job_ids"].as_array().unwrap();
        let step = steps.iter().find(|step| step["key"] == key).unwrap();
        step["job_id"].as_str().unwrap().to_string()
    };
    let id = made["workflow_id"].as_str().unwrap().to_string();
    (id, step("first"), step("second"))
}

/// Cancelling a workflow left every step open for whoever mirrors the jobs from
/// their events.
#[tokio::test]
async fn a_cancelled_workflow_announces_its_steps() {
    let server = Server::start().await;
    server.hook(&["job.cancelled"]).await;
    let mut events = server.listen().await;
    let (workflow, first, second) = workflow(&server).await;
    server
        .ok("POST", &format!("/workflows/{workflow}/cancel"), json!({}))
        .await;
    for id in [&first, &second] {
        assert_eq!(events.of(id, 2).await, ["created", "pending>cancelled"]);
    }
    let sent = server.webhooks("job.cancelled", 2).await;
    assert_eq!(sent.len(), 2);
    for data in &sent {
        assert_eq!(data["status"], "cancelled", "{data}");
        assert_eq!(data["old_status"], "pending", "{data}");
        assert_eq!(data["workflow_id"], workflow.as_str(), "{data}");
        assert_eq!(data["reason"], "workflow_cancelled", "{data}");
    }
    events.quiet().await;
}

/// A dependent is cancelled when its job is dead-lettered, and comes back with
/// it. Whoever heard the one has to hear the other.
#[tokio::test]
async fn dependents_that_come_back_are_announced() {
    let server = Server::start().await;
    server.hook(&["job.retried", "job.cancelled"]).await;
    let mut events = server.listen().await;
    let (workflow, first, second) = workflow(&server).await;

    // The three ways back.
    let retries = [
        (format!("/jobs/{first}/retry"), json!({}), "job_retry"),
        (
            "/jobs/dlq/retry".into(),
            json!({"job_ids": [first]}),
            "dlq_retry",
        ),
        (
            format!("/workflows/{workflow}/retry"),
            json!({}),
            "workflow_retry",
        ),
    ];
    let mut expected = vec!["created"];
    for (path, body, source) in retries {
        let lease = server.claim("one").await;
        let failed = json!({"worker_id": "w", "lease_id": lease, "error": "no"});
        server
            .ok("POST", &format!("/jobs/{first}/fail"), failed)
            .await;
        server.scheduler().update_job_dependencies().await.unwrap();
        let metrics = &server.state.metrics;
        let before = (metrics.jobs_retried.get(), metrics.jobs_pending.get());
        server.ok("POST", &path, body).await;
        // A workflow retry names both steps, the others the one that failed.
        let named = if source == "workflow_retry" { 2 } else { 1 };
        let after = (metrics.jobs_retried.get(), metrics.jobs_pending.get());
        assert_eq!(after, (before.0 + named, before.1 + 2), "{source}");
        expected.extend(["pending>cancelled", "cancelled>pending"]);
        assert_eq!(
            events.of(&second, expected.len()).await,
            expected,
            "{source}"
        );
        expected.clear();
        let sent = server.webhooks("job.retried", 2).await;
        let of = |id: &str| {
            let mine = |data: &&Value| data["job_id"] == id && data["source"] == source;
            sent.iter().filter(mine).count()
        };
        assert_eq!((of(&first), of(&second)), (1, 1), "{source}: {sent:?}");
        sql(
            server.db.pool(),
            "DELETE FROM outgoing_webhook_deliveries WHERE $1 <> ''",
            "all",
        )
        .await;
    }
}

/// The delete trigger cancels what waited for a deleted job, and can tell nobody.
#[tokio::test]
async fn dependents_of_a_deleted_job_are_announced() {
    let server = Server::start().await;
    server.hook(&["job.cancelled"]).await;
    let mut events = server.listen().await;
    let (_, _, second) = workflow(&server).await;
    server
        .ok("DELETE", "/queues/one?delete_jobs=true", json!({}))
        .await;
    assert_eq!(
        events.of(&second, 2).await,
        ["created", "pending>cancelled"]
    );
    let sent = server.webhooks("job.cancelled", 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["job_id"], second.as_str());
    assert_eq!(sent[0]["reason"], "dependency_deleted");
    let history: Vec<String> =
        sqlx::query_scalar("SELECT event_type FROM job_history WHERE job_id = $1")
            .bind(&second)
            .fetch_all(server.db.pool())
            .await
            .unwrap();
    assert!(history.contains(&"cancelled".to_string()), "{history:?}");
}

#[tokio::test]
async fn a_job_that_loses_its_worker_is_announced() {
    let server = Server::start().await;
    let mut events = server.listen().await;
    let lose = "UPDATE jobs SET lease_expires_at = NOW() - INTERVAL '1 second' WHERE id = $1";
    let back = ["created", "pending>processing", "processing>pending"];

    let id = server.enqueue("lost", json!({})).await;
    server.claim("lost").await;
    sql(server.db.pool(), lose, &id).await;
    server.scheduler().recover_expired_leases().await.unwrap();
    assert_eq!(events.of(&id, 3).await, back);

    let id = server.enqueue("gone", json!({})).await;
    let worker = json!({"queue_name": "gone", "hostname": "h", "worker_id": "w"});
    server.ok("POST", "/workers/register", worker).await;
    server.claim("gone").await;
    sql(server.db.pool(), lose, &id).await;
    server.ok("POST", "/workers/w/deregister", json!({})).await;
    assert_eq!(events.of(&id, 3).await, back);
}

/// One event for a worker that comes, one for each change of its status, one
/// when it goes. The heartbeats between them are not events.
#[tokio::test]
async fn workers_are_announced() {
    let server = Server::start().await;
    let mut events = server.listen().await;
    let worker = json!({"queue_name": "q", "hostname": "h", "worker_id": "rest"});
    server.ok("POST", "/workers/register", worker).await;
    for status in ["healthy", "healthy", "draining", "draining"] {
        let beat = json!({"status": status, "current_jobs": 1});
        server.ok("POST", "/workers/rest/heartbeat", beat).await;
    }
    server
        .ok("POST", "/workers/rest/deregister", json!({}))
        .await;
    let expected = ["registered", "is draining", "deregistered"];
    assert_eq!(events.of("rest", 3).await, expected);

    let mut client = WorkerServiceClient::new(server.grpc().await);
    let key = server.key.as_str();
    let register = RegisterWorkerRequest {
        queue_name: "q".to_string(),
        hostname: "h".to_string(),
        worker_id: Some("grpc".to_string()),
        ..Default::default()
    };
    client.register(authorized(key, register)).await.unwrap();
    for status in ["healthy", "", "draining", "healthy"] {
        let beat = HeartbeatRequest {
            worker_id: "grpc".to_string(),
            status: status.to_string(),
            ..Default::default()
        };
        client.heartbeat(authorized(key, beat)).await.unwrap();
    }
    let gone = "UPDATE workers SET last_heartbeat = NOW() - INTERVAL '1 hour' WHERE id = $1";
    sql(server.db.pool(), gone, "grpc").await;
    server.scheduler().cleanup_stale_workers().await.unwrap();
    let leave = DeregisterRequest {
        worker_id: "grpc".to_string(),
    };
    client.deregister(authorized(key, leave)).await.unwrap();
    let expected = ["registered", "is draining", "is offline", "deregistered"];
    assert_eq!(events.of("grpc", 4).await, expected);
    events.quiet().await;
}

// ---- which ones a client gets ----

/// A connection that is written to and read as text. Enough for events, which
/// are small text frames, and for SSE.
struct Client {
    tcp: TcpStream,
    seen: String,
}

impl Client {
    async fn request(tcp: TcpStream, path: &str, headers: &[(&str, &str)]) -> Self {
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n");
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        let mut client = Self {
            tcp,
            seen: String::new(),
        };
        client.tcp.write_all(request.as_bytes()).await.unwrap();
        client.tcp.write_all(b"\r\n").await.unwrap();
        assert!(client.wait_for("\r\n\r\n").await, "{}", client.seen);
        client
    }

    async fn web_socket(tcp: TcpStream, path: &str, key: &str) -> Self {
        let headers = [
            ("Authorization", format!("Bearer {key}")),
            ("Upgrade", "websocket".to_string()),
            ("Connection", "Upgrade".to_string()),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==".to_string()),
            ("Sec-WebSocket-Version", "13".to_string()),
        ];
        let headers = headers.each_ref().map(|(n, v)| (*n, v.as_str()));
        Self::request(tcp, path, &headers).await
    }

    async fn sse(tcp: TcpStream, path: &str, key: &str) -> Self {
        let bearer = format!("Bearer {key}");
        Self::request(tcp, path, &[("Authorization", &bearer)]).await
    }

    fn status(&self) -> &str {
        &self.seen["HTTP/1.1 ".len()..][..3]
    }

    /// One text frame, masked with zeros.
    async fn send(&mut self, command: Value) {
        let text = command.to_string();
        let mut frame = vec![0x81, 0x80 | u8::try_from(text.len()).unwrap(), 0, 0, 0, 0];
        frame.extend(text.as_bytes());
        self.tcp.write_all(&frame).await.unwrap();
    }

    /// `false` when the connection ended or nothing came for a long time.
    async fn read_some(&mut self) -> bool {
        let mut chunk = [0u8; 8192];
        match tokio::time::timeout(PATIENCE, self.tcp.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => {
                self.seen.push_str(&String::from_utf8_lossy(&chunk[..n]));
                true
            }
            _ => false,
        }
    }

    async fn wait_for(&mut self, text: &str) -> bool {
        while !self.seen.contains(text) {
            if !self.read_some().await {
                return false;
            }
        }
        true
    }

    /// Everything the server still sends until it hangs up.
    async fn until_the_end(&mut self) -> Vec<u8> {
        let mut rest = Vec::new();
        let read = self.tcp.read_to_end(&mut rest);
        let _ = tokio::time::timeout(PATIENCE, read).await.expect("no end");
        rest
    }
}

async fn tcp(server: &Server) -> TcpStream {
    TcpStream::connect(server.addr).await.unwrap()
}

/// Which of the jobs `in-a`, `in-b` arrive when one is created in each queue.
async fn arriving(server: &Server, client: &mut Client) -> Vec<&'static str> {
    // The answer comes when the commands before it are done.
    client.seen.clear();
    client.send(json!({"cmd": "Ping"})).await;
    assert!(client.wait_for("\"Ping\"").await);
    client.seen.clear();
    server.publish("a", "in-a").await;
    server.publish("b", "in-b").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.send(json!({"cmd": "Ping"})).await;
    assert!(client.wait_for("\"Ping\"").await);
    let arrived = |id: &&str| client.seen.contains(&format!("\"job_id\":\"{id}\""));
    ["in-a", "in-b"].into_iter().filter(arrived).collect()
}

/// A page that left its last queue used to get the events of all queues.
#[tokio::test]
async fn without_its_last_subscription_a_socket_gets_nothing() {
    let server = Server::start().await;
    let mut client = Client::web_socket(tcp(&server).await, "/api/v1/ws", &server.key).await;
    // The server's own; from here on each is an answer.
    assert!(client.wait_for("\"Ping\"").await);
    assert_eq!(arriving(&server, &mut client).await, ["in-a", "in-b"]);
    client.send(json!({"cmd": "Subscribe", "queue": "a"})).await;
    assert_eq!(arriving(&server, &mut client).await, ["in-a"]);
    client
        .send(json!({"cmd": "Unsubscribe", "queue": "a"}))
        .await;
    assert!(arriving(&server, &mut client).await.is_empty());
}

#[tokio::test]
async fn a_filter_that_nothing_can_match_is_refused() {
    let server = Server::start().await;
    let other_org = seed_org(server.db.pool()).await;
    let stranger = seed_key(server.db.pool(), &other_org, &[]).await;
    let scoped = seed_key(server.db.pool(), &server.org_id, &["b"]).await;
    let job = server.enqueue("a", json!({})).await;

    let key = server.key.as_str();
    let refused = [
        ("queue=", key, 400),
        ("queue=a*", key, 400),
        ("queues=a,,b", key, 400),
        ("job_id=", key, 400),
        ("job_id=%00", key, 400),
        ("events=", key, 400),
        ("events=job.finished", key, 400),
        ("events=job.created,job.finished", key, 400),
        ("events=queue.stats", key, 400),
        ("queues=b,a", scoped.as_str(), 403),
    ];
    for stream in ["ws", "events"] {
        for (query, key, status) in refused {
            let path = format!("/api/v1/{stream}?{query}");
            let mut client = Client::web_socket(tcp(&server).await, &path, key).await;
            assert_eq!(client.status(), status.to_string(), "{path}");
            assert!(client.wait_for("\"message\":").await, "{}", client.seen);
        }
    }

    // A job the key cannot see is no different from one that does not exist.
    let mut answers = HashMap::new();
    for (what, key, query) in [
        ("unknown", key, "job_id=nothing".to_string()),
        (
            "another organization's",
            stranger.as_str(),
            format!("job_id={job}"),
        ),
        ("out of scope", scoped.as_str(), format!("job_id={job}")),
        ("in another queue", key, format!("job_id={job}&queue=b")),
    ] {
        let path = format!("/api/v1/events?{query}");
        let mut client = Client::sse(tcp(&server).await, &path, key).await;
        assert_eq!(client.status(), "404", "{what}");
        assert!(client.wait_for("}").await);
        let body = client.seen.split("\r\n\r\n").nth(1).unwrap().to_string();
        answers.insert(body, what);
    }
    assert_eq!(answers.len(), 1, "{answers:?}");
}

#[tokio::test]
async fn a_filter_that_can_match_is_applied() {
    let server = Server::start().await;
    let job = server.enqueue("a", json!({})).await;
    let elsewhere = server.enqueue("b", json!({})).await;
    let lease = server.claim("a").await;
    let queries = [
        ("queue=*", "JobStatusChange", None),
        ("queues=a,c", "JobStatusChange", Some(elsewhere.as_str())),
        // The name the SDKs use, and one they have for an event that never comes.
        (
            "events=job.status_changed",
            "JobStatusChange",
            Some("JobCompleted"),
        ),
        (
            "events=job.completed,job.started",
            "JobCompleted",
            Some("JobStatusChange"),
        ),
        (
            "job_id=THE_JOB",
            "JobStatusChange",
            Some(elsewhere.as_str()),
        ),
        ("worker_id=w2", "WorkerRegistered", Some("JobStatusChange")),
    ];
    let mut clients = Vec::new();
    for stream in ["ws", "events"] {
        for (query, wanted, unwanted) in queries {
            let path = format!("/api/v1/{stream}?{}", query.replace("THE_JOB", &job));
            let tcp = tcp(&server).await;
            let client = if stream == "ws" {
                Client::web_socket(tcp, &path, &server.key).await
            } else {
                Client::sse(tcp, &path, &server.key).await
            };
            assert!(["101", "200"].contains(&client.status()), "{path}");
            clients.push((path, client, wanted, unwanted));
        }
    }
    server.claim("b").await;
    let done = json!({"worker_id": "w", "lease_id": lease});
    server
        .ok("POST", &format!("/jobs/{job}/complete"), done)
        .await;
    for worker in ["w1", "w2"] {
        let worker = json!({"queue_name": "a", "hostname": "h", "worker_id": worker});
        server.ok("POST", "/workers/register", worker).await;
    }
    for (path, client, wanted, unwanted) in &mut clients {
        let wanted = format!("\"type\":\"{wanted}\"");
        assert!(client.wait_for(&wanted).await, "{path}: {}", client.seen);
        if let Some(unwanted) = unwanted {
            assert!(!client.seen.contains(*unwanted), "{path}: {}", client.seen);
        }
    }
}

/// A Redis whose new connections take a while, as one across a network does.
async fn slow_redis(url: &str) -> String {
    let target = url::Url::parse(url).unwrap();
    let target = (
        target.host_str().unwrap().to_string(),
        target.port().unwrap_or(6379),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut inbound, _) = listener.accept().await.unwrap();
            let target = target.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let mut outbound = TcpStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    });
    format!("redis://{addr}")
}

/// The answer came before the server listened: a client that created a job right
/// after it had connected missed the job's events.
#[tokio::test]
async fn an_event_right_after_the_answer_arrives() {
    let redis = TestRedis::new().await;
    let slow = slow_redis(&redis.url).await;
    let server = Server::with_redis(redis, &slow).await;

    let mut socket = Client::web_socket(tcp(&server).await, "/api/v1/ws", &server.key).await;
    server.publish("a", "at-once").await;
    assert!(socket.wait_for("at-once").await, "{}", socket.seen);

    let mut stream = Client::sse(tcp(&server).await, "/api/v1/events", &server.key).await;
    server.publish("a", "at-once-too").await;
    assert!(stream.wait_for("at-once-too").await, "{}", stream.seen);
}

// ---- how a client tells the API from a proxy ----

/// The SDKs take an answer for the API's own when it has `X-Api-Version`, or an
/// error with a text `code` and `message`. A proxy's page has neither.
#[tokio::test]
async fn every_answer_says_that_it_comes_from_the_api() {
    let server = Server::start().await;
    let job = server.enqueue("a", json!({})).await;
    let big = "x".repeat(3 * 1024 * 1024);
    // A connection each: the one of the body that is too large is closed by the server.
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let mut requests: Vec<(&str, String, &str, &str)> = vec![
        ("GET", "/health".into(), "", "good"),
        ("GET", "/health/live".into(), "", "good"),
        ("GET", "/api/v1/jobs".into(), "", "good"),
        ("GET", "/api/v1/jobs".into(), "", "bad"),
        ("GET", "/api/v1/jobs".into(), "", "none"),
        ("GET", "/api/v1/jobs/nothing".into(), "", "good"),
        ("GET", "/api/v1/unknown".into(), "", "good"),
        ("GET", "/unknown".into(), "", "none"),
        ("DELETE", "/api/v1/dashboard".into(), "", "good"),
        ("POST", "/health".into(), "", "none"),
        ("POST", "/api/v1/jobs".into(), "{", "good"),
        ("POST", "/api/v1/jobs".into(), "{}", "good"),
        ("POST", "/api/v1/jobs".into(), &big, "good"),
        ("POST", format!("/api/v1/jobs/{job}/complete"), "{}", "good"),
        ("POST", "/api/v1/billing/webhook".into(), "{}", "none"),
        ("GET", "/api/v1/admin/stats".into(), "", "none"),
        ("OPTIONS", "/api/v1/jobs".into(), "", "none"),
        // Realtime requests that become no stream: no upgrade, no key, a
        // filter that is refused, a job that is not there.
        ("GET", "/api/v1/ws".into(), "", "good"),
        ("GET", "/api/v1/ws".into(), "", "none"),
        ("GET", "/api/v1/events".into(), "", "bad"),
        ("GET", "/api/v1/events?events=nothing".into(), "", "good"),
        ("GET", "/api/v1/events/jobs/nothing".into(), "", "good"),
    ];
    requests.extend(
        ["/api/v1/events", "/api/v1/events/queues/a"].map(|path| ("GET", path.into(), "", "good")),
    );
    requests.push(("GET", format!("/api/v1/events/jobs/{job}"), "", "good"));
    for (method, path, body, key) in &requests {
        let mut request = http
            .request(
                method.parse().unwrap(),
                format!("http://{}{path}", server.addr),
            )
            .header("content-type", "application/json")
            .body(body.to_string());
        if *key != "none" {
            let key = if *key == "good" {
                &server.key
            } else {
                "sp_test_no"
            };
            request = request.bearer_auth(key);
        }
        let response = request.send().await.unwrap();
        let what = format!("{method} {path} ({key} key): {}", response.status());
        let version = response.headers().get("x-api-version");
        assert_eq!(version.map(|v| v.as_bytes()), Some(&b"1"[..]), "{what}");
        if response.status().is_client_error() || response.status().is_server_error() {
            let error: Value = response.json().await.expect(&what);
            assert!(error["code"].is_string(), "{what} {error}");
            assert!(error["message"].is_string(), "{what} {error}");
        }
    }

    let upgrade = Client::web_socket(tcp(&server).await, "/api/v1/ws", &server.key).await;
    assert_eq!(upgrade.status(), "101");
    assert!(
        upgrade.seen.contains("x-api-version: 1"),
        "{}",
        upgrade.seen
    );
    let refused = Client::web_socket(tcp(&server).await, "/api/v1/ws?queue=", &server.key).await;
    assert_eq!(refused.status(), "400");
    assert!(
        refused.seen.contains("x-api-version: 1"),
        "{}",
        refused.seen
    );
}

// ---- how a stream ends ----

/// A connection that takes next to nothing before it is full.
async fn narrow(addr: SocketAddr) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    socket.connect(addr).await.unwrap()
}

/// A client that stops reading kept its stream past every limit, with a Redis
/// connection that nobody emptied.
#[tokio::test]
async fn a_client_that_stops_reading_is_given_up() {
    let server = Server::start().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(server.state.clone());
    let never = Shutdown::default();
    tokio::spawn(async move {
        spooled_backend::api::serve::serve(listener, app, Duration::from_secs(1), &never).await
    });
    let listeners = || async {
        let mut redis = server.cache.get_connection().await.unwrap();
        let (_, count): (String, i64) = redis::cmd("PUBSUB")
            .arg("NUMSUB")
            .arg(server.channel())
            .query_async(&mut redis)
            .await
            .unwrap();
        count
    };

    let _socket = Client::web_socket(narrow(addr).await, "/api/v1/ws", &server.key).await;
    let _stream = Client::sse(narrow(addr).await, "/api/v1/events", &server.key).await;
    let mut reader = Client::sse(narrow(addr).await, "/api/v1/events", &server.key).await;
    assert_eq!(listeners().await, 3);

    let event = json!({"type": "JobCompleted", "data": {
        "job_id": "big", "queue_name": "a", "duration_ms": 1, "result": "x".repeat(500_000),
        "timestamp": chrono::Utc::now().to_rfc3339(),
    }})
    .to_string();
    let started = Instant::now();
    while listeners().await > 1 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "still listening"
        );
        server
            .cache
            .publish(&server.channel(), &event)
            .await
            .unwrap();
        // The third one reads, and stays.
        for _ in 0..200 {
            let read = reader.read_some();
            if tokio::time::timeout(Duration::from_millis(5), read)
                .await
                .is_err()
            {
                break;
            }
        }
        reader.seen.clear();
    }
    server.publish("a", "still-here").await;
    assert!(reader.wait_for("still-here").await);
}

/// The real server, ended when dropped.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

async fn child_database_url(db: &TestDatabase) -> String {
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let Ok(admin) = std::env::var("TEST_DATABASE_URL") else {
        // The credentials of the container image.
        let options = db.pool.connect_options();
        let (host, port) = (options.get_host(), options.get_port());
        return format!("postgres://postgres:postgres@{host}:{port}/{name}");
    };
    let mut url = url::Url::parse(&admin).unwrap();
    url.set_path(&format!("/{name}"));
    url.to_string()
}

/// One open stream used to hold every stop for 30 seconds, with the port already
/// closed, and job streams went on claiming.
#[tokio::test]
async fn a_stop_sends_the_streams_away_and_ends_quickly() {
    let server = Server::start().await;
    let (port, grpc_port) = (free_port(), free_port());
    let mut process = Process(
        Command::new(env!("CARGO_BIN_EXE_spooled-backend"))
            .current_dir(std::env::temp_dir())
            .env("DATABASE_URL", child_database_url(&server.db).await)
            .env("REDIS_URL", &server._redis.url)
            .env("DATABASE_MAX_CONNECTIONS", "10")
            .env("HOST", "127.0.0.1")
            .env("PORT", port.to_string())
            .env("GRPC_PORT", grpc_port.to_string())
            .env("METRICS_PORT", free_port().to_string())
            .env("RUST_ENV", "development")
            .env("RUST_LOG", "warn")
            .env_remove("GRPC_TLS_ENABLED")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the server"),
    );
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let started = Instant::now();
    while TcpStream::connect(addr).await.is_err()
        || TcpStream::connect(("127.0.0.1", grpc_port)).await.is_err()
    {
        assert!(started.elapsed() < Duration::from_secs(60), "not up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let key = server.key.as_str();
    let to = || async { TcpStream::connect(addr).await.unwrap() };
    let mut socket = Client::web_socket(to().await, "/api/v1/ws", key).await;
    assert!(socket.wait_for("\"Ping\"").await);
    let mut streams = Vec::new();
    let waiting = server.enqueue("elsewhere", json!({})).await;
    for path in [
        "/api/v1/events".to_string(),
        "/api/v1/events/queues/a".to_string(),
        format!("/api/v1/events/jobs/{waiting}"),
    ] {
        let mut stream = Client::sse(to().await, &path, key).await;
        assert!(stream.wait_for(": connected").await, "{path}");
        streams.push((path, stream));
    }
    let mut client = QueueServiceClient::new(channel(grpc_port).await);
    let job_stream = StreamJobsRequest {
        queue_name: "streamed".to_string(),
        worker_id: "w".to_string(),
        lease_duration_secs: 60,
    };
    let mut jobs = client
        .stream_jobs(authorized(key, job_stream))
        .await
        .unwrap()
        .into_inner();
    server.enqueue("streamed", json!({})).await;
    jobs.next().await.unwrap().unwrap();
    let (_ops, requests) = tokio::sync::mpsc::channel::<ProcessRequest>(1);
    let requests = tokio_stream::wrappers::ReceiverStream::new(requests);
    let mut both_ways = client
        .process_jobs(authorized(key, requests))
        .await
        .unwrap()
        .into_inner();

    // Clients that stopped reading, with more waiting for them than fits.
    let _stuck = (
        Client::web_socket(narrow(addr).await, "/api/v1/ws", key).await,
        Client::sse(narrow(addr).await, "/api/v1/events", key).await,
    );
    let big = "x".repeat(50_000);
    for _ in 0..60 {
        server.publish("a", &big).await;
    }
    // A connection that is kept open for the next request, and a request that
    // is waiting for a lock.
    let mut idle = Client::request(to().await, "/health/live", &[]).await;
    let mut lock = server.db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(&waiting)
        .execute(&mut *lock)
        .await
        .unwrap();
    let cancel = reqwest::Client::new()
        .delete(format!("http://{addr}/api/v1/jobs/{waiting}"))
        .bearer_auth(key)
        .send();
    let cancel = tokio::spawn(cancel);
    tokio::time::sleep(Duration::from_millis(500)).await;

    let stopped = Instant::now();
    let pid = process.0.id().to_string();
    assert!(Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap()
        .success());
    let too_late = tokio::spawn({
        let (db, org_id) = (Arc::clone(&server.db.pool), server.org_id.clone());
        // The worker finishes its job, which made the stream claim the next.
        async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            sqlx::query(
                "WITH done AS (UPDATE jobs SET status = 'completed' WHERE queue_name = 'streamed') \
                 INSERT INTO jobs (id, organization_id, queue_name, payload, status, created_at, updated_at) \
                 VALUES ('too-late', $1, 'streamed', '{}', 'pending', NOW(), NOW())",
            )
            .bind(org_id)
            .execute(&*db)
            .await
            .unwrap();
        }
    });

    // What was asked is answered, by the API; what was not is hung up on.
    let rest = idle.until_the_end().await;
    assert!(rest.is_empty(), "{:?}", String::from_utf8_lossy(&rest));
    lock.rollback().await.unwrap();
    let cancelled = cancel.await.unwrap().unwrap();
    assert_eq!(cancelled.status().as_u16(), 204);
    assert_eq!(cancelled.headers()["x-api-version"], "1");

    // 1001, going away: every installed client connects again.
    let rest = socket.until_the_end().await;
    let close = [
        &[0x88][..],
        &[2 + 20],
        &1001u16.to_be_bytes(),
        b"server is restarting",
    ]
    .concat();
    assert!(
        rest.ends_with(&close),
        "{:?}",
        String::from_utf8_lossy(&rest)
    );
    for (path, stream) in &mut streams {
        let rest = stream.until_the_end().await;
        assert!(rest.ends_with(b"0\r\n\r\n"), "{path} was cut off: {rest:?}");
    }
    for (what, status) in [
        ("StreamJobs", jobs.next().await.unwrap().unwrap_err()),
        ("ProcessJobs", both_ways.next().await.unwrap().unwrap_err()),
    ] {
        assert_eq!(status.code(), tonic::Code::Unavailable, "{what}: {status}");
    }
    let status = loop {
        if let Some(status) = process.0.try_wait().unwrap() {
            break status;
        }
        assert!(stopped.elapsed() < Duration::from_secs(9), "still running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "{status}");
    too_late.await.unwrap();
    let left: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = 'too-late'")
        .fetch_one(server.db.pool())
        .await
        .unwrap();
    assert_eq!(left, "pending");
}

/// Every open stream gets a copy of an event, so a large result stays out of it.
/// The job and its webhook have it whole.
#[tokio::test]
async fn a_large_result_is_left_out_of_the_event_only() {
    let server = Server::start().await;
    server.hook(&["job.completed"]).await;
    let mut events = server.listen().await;
    for (size, omitted) in [(1_000, false), (100_000, true)] {
        let id = server.enqueue("large", json!({})).await;
        let lease = server.claim("large").await;
        let result = json!({"text": "x".repeat(size)});
        let done = json!({"worker_id": "w", "lease_id": lease, "result": result});
        server
            .ok("POST", &format!("/jobs/{id}/complete"), done)
            .await;

        let event = tokio::time::timeout(PATIENCE, async {
            loop {
                let message = events.messages.next().await.unwrap();
                let text: String = message.get_payload().unwrap();
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["type"] == "JobCompleted" && event["data"]["job_id"] == id {
                    return event;
                }
            }
        })
        .await
        .unwrap();
        let data = &event["data"];
        let text: String = data.to_string().chars().take(300).collect();
        assert_eq!(data.get("result").is_none(), omitted, "{size}: {text}");
        assert_eq!(data.get("result_omitted").is_some(), omitted);

        let job = server.ok("GET", &format!("/jobs/{id}"), json!({})).await;
        assert_eq!(job["result"], result);
    }
    let sent = server.webhooks("job.completed", 2).await;
    assert!(sent.iter().any(|hook| hook.to_string().len() > 100_000));
}
