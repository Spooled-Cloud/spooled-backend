#![cfg(feature = "docker-tests")]
//! How a workflow ends when steps are deleted, cancelled or retried, and what
//! queues, workers and dependencies say about themselves.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use futures::StreamExt;
use prost::Message;
use serde_json::{json, Value};
use sqlx::PgPool;
use tonic::Streaming;
use tower::ServiceExt;

use spooled_backend::api::{router, AppState};
use spooled_backend::config::{QueueSettings, Settings, WorkerSettings};
use spooled_backend::db::Database;
use spooled_backend::grpc::proto::process_request::Request as Op;
use spooled_backend::grpc::proto::process_response::Response as Answer;
use spooled_backend::grpc::proto::queue_service_server::QueueService;
use spooled_backend::grpc::proto::{FailRequest, ProcessRequest, ProcessResponse, ReleaseRequest};
use spooled_backend::grpc::services::QueueServiceImpl;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;
use spooled_backend::scheduler::Scheduler;

use common::TestDatabase;

const WORKER: &str = "worker-a";

struct Tenant {
    org: String,
    key: String,
}

async fn tenant(pool: &PgPool, limits: Value) -> Tenant {
    let org = uuid::Uuid::new_v4().to_string();
    let slug = format!("flow-{}", &org[..8]);
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, custom_limits) \
         VALUES ($1, $2, $2, 'pro', $3 || '{\"rate_limit_requests_per_second\": 100000, \"rate_limit_burst\": 100000}')",
    )
    .bind(&org)
    .bind(&slug)
    .bind(limits)
    .execute(pool)
    .await
    .expect("seed org");
    let key = key(pool, &org, &["*"]).await;
    Tenant { org, key }
}

async fn key(pool: &PgPool, org: &str, queues: &[&str]) -> String {
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues) \
         VALUES ($1, $2, $3, $4, $5, 'flow', $6)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(org)
    .bind(bcrypt::hash(&key, 4).expect("hash key"))
    .bind(key.chars().take(8).collect::<String>())
    .bind(spooled_backend::models::api_key_lookup_hash(&key))
    .bind(queues.iter().map(|q| q.to_string()).collect::<Vec<_>>())
    .execute(pool)
    .await
    .expect("seed key");
    key
}

fn app(db: &TestDatabase) -> Router {
    router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        None,
        Metrics::new(),
        Settings::load_for_testing(),
    ))
}

fn scheduler(db: &TestDatabase) -> Scheduler {
    Scheduler::new(
        Arc::clone(&db.pool),
        None,
        Arc::new(Metrics::new()),
        Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 4)),
    )
}

fn grpc_service(db: &TestDatabase) -> QueueServiceImpl {
    QueueServiceImpl::new(
        Arc::clone(&db.pool),
        Arc::new(Metrics::new()),
        None,
        Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 4)),
        QueueSettings {
            default_max_retries: 3,
            default_timeout_secs: 300,
            max_payload_size_bytes: 1024 * 1024,
        },
        false,
        WorkerSettings {
            heartbeat_interval_secs: 10,
            lease_duration_secs: 30,
            grpc_default_lease_duration_secs: 300,
            max_concurrency: 10,
        },
    )
}

fn grpc<T>(key: &str, body: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(body);
    request
        .metadata_mut()
        .insert("x-api-key", key.parse().unwrap());
    request
}

/// One ProcessJobs operation and its answer.
async fn process(service: &QueueServiceImpl, key: &str, op: Op) -> Answer {
    let body = ProcessRequest { request: Some(op) }.encode_to_vec();
    let mut bytes = vec![0u8];
    bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&body);
    let mut codec = tonic_prost::ProstCodec::<ProcessResponse, ProcessRequest>::default();
    let streaming = Streaming::new_request(
        tonic::codec::Codec::decoder(&mut codec),
        Body::from(bytes),
        None,
        Some(4 * 1024 * 1024),
    );
    let stream = service.process_jobs(grpc(key, streaming)).await.unwrap();
    let mut answers: Vec<_> = stream.into_inner().collect().await;
    answers.remove(0).unwrap().response.unwrap()
}

async fn full_call(
    app: &Router,
    method: &str,
    uri: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {key}"));
    if body.is_some() {
        req = req.header("Content-Type", "application/json");
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let res = app
        .clone()
        .oneshot(req.body(body).unwrap())
        .await
        .expect("request");
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    let text = || Value::String(String::from_utf8_lossy(&bytes).into());
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or_else(|_| text()),
    )
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, _, body) = full_call(app, method, uri, key, body).await;
    (status, body)
}

async fn exec(pool: &PgPool, sql: &'static str, id: &str) {
    sqlx::query(sql).bind(id).execute(pool).await.expect(sql);
}

async fn text(pool: &PgPool, sql: &'static str, id: &str) -> String {
    sqlx::query_scalar::<_, Option<String>>(sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .expect(sql)
        .flatten()
        .unwrap_or_default()
}

const JOB_STATUS: &str = "SELECT status FROM jobs WHERE id = $1";

async fn blocked_or_done<T>(pool: &PgPool, task: &tokio::task::JoinHandle<T>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 || task.is_finished() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nobody waited for a lock");
}

/// A workflow made by the API: its id and those of its steps by key. A step is
/// its key, its queue and what it waits for.
struct Flow {
    id: String,
    steps: Value,
}

impl Flow {
    async fn new(app: &Router, t: &Tenant, steps: &[(&str, &str, &[&str])]) -> Flow {
        let jobs: Vec<Value> = steps
            .iter()
            .map(|(key, queue, after)| {
                json!({"key": key, "queue_name": queue, "payload": {}, "depends_on": after, "max_retries": 3})
            })
            .collect();
        let body = Some(json!({"name": "flow", "jobs": jobs}));
        let (status, made) = call(app, "POST", "/api/v1/workflows", &t.key, body).await;
        assert_eq!(status, StatusCode::OK, "{made}");
        let mut steps = json!({});
        for job in made["job_ids"].as_array().unwrap() {
            steps[job["key"].as_str().unwrap()] = job["job_id"].clone();
        }
        Flow {
            id: made["workflow_id"].as_str().unwrap().to_string(),
            steps,
        }
    }

    fn step(&self, key: &str) -> &str {
        self.steps[key].as_str().unwrap()
    }

    fn uri(&self) -> String {
        format!("/api/v1/workflows/{}", self.id)
    }

    /// `status|completed_jobs|failed_jobs`.
    async fn state(&self, pool: &PgPool) -> String {
        let sql = "SELECT CONCAT_WS('|', status, completed_jobs, failed_jobs) FROM workflows WHERE id = $1";
        text(pool, sql, &self.id).await
    }
}

/// Claim one job of a queue: its id and lease.
async fn claim(app: &Router, t: &Tenant, queue: &str) -> (String, String) {
    let body = Some(json!({"queue_name": queue, "worker_id": WORKER, "limit": 1}));
    let (status, body) = call(app, "POST", "/api/v1/jobs/claim", &t.key, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let job = &body["jobs"][0];
    (
        job["id"].as_str().expect("a job to claim").to_string(),
        job["lease_id"].as_str().unwrap().to_string(),
    )
}

async fn settle(app: &Router, t: &Tenant, how: &str, job: &(String, String)) {
    let body = json!({"worker_id": WORKER, "lease_id": job.1, "error": "no"});
    let uri = format!("/api/v1/jobs/{}/{how}", job.0);
    let (status, body) = call(app, "POST", &uri, &t.key, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Claim the job of a queue and fail it for good.
async fn dead_letter(db: &TestDatabase, app: &Router, t: &Tenant, queue: &str) -> String {
    let job = claim(app, t, queue).await;
    let sql = "UPDATE jobs SET retry_count = max_retries WHERE id = $1";
    exec(db.pool(), sql, &job.0).await;
    settle(app, t, "fail", &job).await;
    job.0
}

// ---- lost steps ----

/// The outcome was counted from the steps that were left: without the failed one
/// the workflow had succeeded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_purged_failure_still_fails_the_workflow() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let flow = Flow::new(&app, &t, &[("a", "qa", &[]), ("c", "qc", &[])]).await;
    dead_letter(&db, &app, &t, "qa").await;
    let c = claim(&app, &t, "qc").await;
    assert_eq!(flow.state(db.pool()).await, "running|0|1");
    let purge = Some(json!({"confirm": true}));
    let (_, purged) = call(&app, "POST", "/api/v1/jobs/dlq/purge", &t.key, purge).await;
    assert_eq!(purged["purged_count"], 1);
    settle(&app, &t, "complete", &c).await;
    assert_eq!(flow.state(db.pool()).await, "failed|1|1");
    let (_, detail) = call(&app, "GET", &flow.uri(), &t.key, None).await;
    let progress = json!({"total": 2, "completed": 1, "failed": 1, "pending": 0, "processing": 0, "cancelled": 0});
    assert_eq!(detail["progress"], progress);
}

/// The same for steps that never ran: their queue was deleted, or their time
/// was over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workflow_whose_step_never_ran_ends_cancelled() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let steps: &[(&str, &str, &[&str])] = &[("a", "qa", &[]), ("b", "qb", &["a"])];
    let by_queue = Flow::new(&app, &t, steps).await;
    let a = claim(&app, &t, "qa").await;
    settle(&app, &t, "complete", &a).await;
    let delete = "/api/v1/queues/qb?delete_jobs=true";
    let (status, _) = call(&app, "DELETE", delete, &t.key, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    scheduler(&db).update_job_dependencies().await.unwrap();
    assert_eq!(by_queue.state(db.pool()).await, "cancelled|1|0");

    // Nothing is left of this one. It kept its place under the plan's limit.
    let emptied = Flow::new(&app, &t, &[("a", "qc", &[]), ("b", "qc", &[])]).await;
    let delete = "/api/v1/queues/qc?delete_jobs=true";
    call(&app, "DELETE", delete, &t.key, None).await;
    scheduler(&db).update_job_dependencies().await.unwrap();
    assert_eq!(emptied.state(db.pool()).await, "cancelled|0|0");

    // Expired while another step runs.
    let expired = Flow::new(&app, &t, &[("a", "qd", &[]), ("c", "qe", &[])]).await;
    let c = claim(&app, &t, "qe").await;
    let sql = "UPDATE jobs SET expires_at = NOW() - INTERVAL '1 second' WHERE id = $1";
    exec(db.pool(), sql, expired.step("a")).await;
    scheduler(&db).cleanup_stale_workers().await.unwrap();
    assert_eq!(expired.state(db.pool()).await, "running|0|0");
    settle(&app, &t, "complete", &c).await;
    assert_eq!(expired.state(db.pool()).await, "cancelled|1|0");
}

/// One statement deletes several steps, and cancelling what waited for one of them
/// ends the workflow: by then all of them must count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steps_that_are_deleted_together_all_count() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let steps: &[(&str, &str, &[&str])] = &[
        ("waits", "q", &[]),
        ("fails", "q", &[]),
        ("works", "q", &[]),
        ("after", "other", &["waits"]),
    ];
    let flow = Flow::new(&app, &t, steps).await;
    // In the order in which the rows lie in the table: the open one goes first.
    for (step, status) in [("works", "completed"), ("fails", "deadletter")] {
        sqlx::query("UPDATE jobs SET status = $2, completed_at = NOW() WHERE id = $1")
            .bind(flow.step(step))
            .bind(status)
            .execute(db.pool())
            .await
            .unwrap();
    }
    let delete = "/api/v1/queues/q?delete_jobs=true";
    let (status, _) = call(&app, "DELETE", delete, &t.key, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        text(db.pool(), JOB_STATUS, flow.step("after")).await,
        "cancelled"
    );
    assert_eq!(flow.state(db.pool()).await, "failed|1|1");
    let (_, detail) = call(&app, "GET", &flow.uri(), &t.key, None).await;
    let progress = json!({"total": 4, "completed": 1, "failed": 1, "pending": 0, "processing": 0, "cancelled": 2});
    assert_eq!(detail["progress"], progress);
}

/// A workflow may take longer than finished jobs are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finished_steps_do_not_vanish_from_a_running_workflow() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let steps: &[(&str, &str, &[&str])] =
        &[("a", "qa", &[]), ("b", "qb", &["a"]), ("c", "qc", &["b"])];
    let flow = Flow::new(&app, &t, steps).await;
    for queue in ["qa", "qb"] {
        let job = claim(&app, &t, queue).await;
        settle(&app, &t, "complete", &job).await;
        let sql = "UPDATE jobs SET completed_at = NOW() - INTERVAL '40 days', \
                                   created_at = NOW() - INTERVAL '41 days' WHERE id = $1";
        exec(db.pool(), sql, &job.0).await;
    }
    scheduler(&db).cleanup_stale_workers().await.unwrap();
    assert_eq!(
        text(db.pool(), JOB_STATUS, flow.step("a")).await,
        "completed"
    );
    // A server of an older version deletes them. They have succeeded all the same.
    exec(db.pool(), "DELETE FROM jobs WHERE id = $1", flow.step("a")).await;
    let c = claim(&app, &t, "qc").await;
    settle(&app, &t, "complete", &c).await;
    assert_eq!(flow.state(db.pool()).await, "completed|3|0");

    // With the workflow its steps go, and what was noted about the lost one.
    let sql = "UPDATE workflows SET completed_at = NOW() - INTERVAL '40 days' WHERE id = $1";
    exec(db.pool(), sql, &flow.id).await;
    let sql = "UPDATE jobs SET completed_at = NOW() - INTERVAL '40 days' WHERE workflow_id = $1";
    exec(db.pool(), sql, &flow.id).await;
    scheduler(&db).cleanup_stale_workers().await.unwrap();
    let left = "SELECT (SELECT COUNT(*) FROM jobs WHERE workflow_id = $1)::TEXT";
    assert_eq!(text(db.pool(), left, &flow.id).await, "0");
    let noted = "SELECT COUNT(*)::TEXT FROM workflow_lost_steps WHERE workflow_id = $1";
    assert_eq!(text(db.pool(), noted, &flow.id).await, "0");
}

/// A retry can only bring back what is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_does_not_forget_a_purged_failure() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let flow = Flow::new(&app, &t, &[("a", "qa", &[]), ("b", "qb", &[])]).await;
    dead_letter(&db, &app, &t, "qa").await;
    dead_letter(&db, &app, &t, "qb").await;
    assert_eq!(flow.state(db.pool()).await, "failed|0|2");
    let purge = Some(json!({"confirm": true, "queue_name": "qa"}));
    call(&app, "POST", "/api/v1/jobs/dlq/purge", &t.key, purge).await;
    let retry = format!("{}/retry", flow.uri());
    let (status, body) = call(&app, "POST", &retry, &t.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(flow.state(db.pool()).await, "running|0|1");
    let b = claim(&app, &t, "qb").await;
    settle(&app, &t, "complete", &b).await;
    assert_eq!(flow.state(db.pool()).await, "failed|1|1");
}

// ---- cancelled workflows ----

/// A step that ran when its workflow was cancelled was run again after it failed
/// or lost its worker, up to its last retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_of_a_cancelled_workflow_is_not_run_again() {
    let db = TestDatabase::new().await;
    let (app, t) = (
        app(&db),
        tenant(db.pool(), json!({"max_workflows": 100})).await,
    );
    let service = grpc_service(&db);
    for path in [
        "rest",
        "unary",
        "stream",
        "lease",
        "offline",
        "deregister",
        "older server",
    ] {
        let flow = Flow::new(&app, &t, &[("a", "q", &[]), ("b", "q2", &["a"])]).await;
        let register = json!({"queue_name": "q", "hostname": "h", "worker_id": WORKER});
        let uri = "/api/v1/workers/register";
        let (status, _) = call(&app, "POST", uri, &t.key, Some(register)).await;
        assert_eq!(status, StatusCode::CREATED);
        let job = claim(&app, &t, "q").await;
        let cancel = format!("{}/cancel", flow.uri());
        let (status, _) = call(&app, "POST", &cancel, &t.key, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(text(db.pool(), JOB_STATUS, &job.0).await, "processing");

        let fail = FailRequest {
            job_id: job.0.clone(),
            worker_id: WORKER.into(),
            lease_id: job.1.clone(),
            error: "no".into(),
            ..Default::default()
        };
        let lease_over =
            "UPDATE jobs SET lease_expires_at = NOW() - INTERVAL '1 second' WHERE id = $1";
        match path {
            "rest" => settle(&app, &t, "fail", &job).await,
            "unary" => {
                let answer = service.fail(grpc(&t.key, fail)).await.unwrap().into_inner();
                assert!(answer.success && !answer.will_retry, "{answer:?}");
            }
            "stream" => match process(&service, &t.key, Op::Fail(fail)).await {
                Answer::Fail(answer) => assert!(!answer.will_retry, "{answer:?}"),
                other => panic!("{other:?}"),
            },
            "lease" => {
                exec(db.pool(), lease_over, &job.0).await;
                scheduler(&db).recover_expired_leases().await.unwrap();
            }
            "offline" => {
                exec(db.pool(), lease_over, &job.0).await;
                let sql =
                    "UPDATE workers SET last_heartbeat = NOW() - INTERVAL '1 hour' WHERE id = $1";
                exec(db.pool(), sql, WORKER).await;
                scheduler(&db).cleanup_stale_workers().await.unwrap();
            }
            "deregister" => {
                exec(db.pool(), lease_over, &job.0).await;
                let uri = format!("/api/v1/workers/{WORKER}/deregister");
                call(&app, "POST", &uri, &t.key, None).await;
            }
            _ => {
                let sql = "UPDATE jobs SET status = 'scheduled', lease_id = NULL, \
                           lease_expires_at = NULL, assigned_worker_id = NULL WHERE id = $1";
                exec(db.pool(), sql, &job.0).await;
                scheduler(&db).update_job_dependencies().await.unwrap();
            }
        }
        assert_eq!(
            text(db.pool(), JOB_STATUS, &job.0).await,
            "cancelled",
            "{path}"
        );
        let last = "SELECT event_type FROM job_history WHERE job_id = $1 ORDER BY created_at DESC, id LIMIT 1";
        assert_eq!(text(db.pool(), last, &job.0).await, "cancelled", "{path}");
        assert!(
            flow.state(db.pool()).await.starts_with("cancelled|"),
            "{path}"
        );
    }
    let (_, usage) = call(&app, "GET", "/api/v1/organizations/usage", &t.key, None).await;
    assert_eq!(usage["usage"]["active_jobs"]["current"], 0, "{usage}");
}

/// Its counters stood still from the moment it was cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_workflow_counts_the_steps_that_still_end() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let flow = Flow::new(
        &app,
        &t,
        &[("a", "qa", &[]), ("b", "qb", &[]), ("c", "qc", &[])],
    )
    .await;
    let a = claim(&app, &t, "qa").await;
    // From the first claim on it runs, and not only when that step has ended.
    assert_eq!(flow.state(db.pool()).await, "running|0|0");
    let started = "SELECT started_at::TEXT FROM workflows WHERE id = $1";
    assert_ne!(text(db.pool(), started, &flow.id).await, "");
    let b = claim(&app, &t, "qb").await;
    let cancel = format!("{}/cancel", flow.uri());
    let (_, cancelled) = call(&app, "POST", &cancel, &t.key, None).await;
    let at = "SELECT completed_at::TEXT FROM workflows WHERE id = $1";
    let ended = text(db.pool(), at, &flow.id).await;
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    settle(&app, &t, "complete", &a).await;
    let sql = "UPDATE jobs SET retry_count = max_retries WHERE id = $1";
    exec(db.pool(), sql, &b.0).await;
    settle(&app, &t, "fail", &b).await;
    assert_eq!(flow.state(db.pool()).await, "cancelled|1|1");
    assert_eq!(text(db.pool(), at, &flow.id).await, ended);
}

/// A retry looked at the workflow before it took its lock: when a cancel came
/// in between, both succeeded and the step ran in a cancelled workflow.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_beside_a_cancel_leaves_nothing_to_run() {
    let db = TestDatabase::new().await;
    let (app, t) = (
        app(&db),
        tenant(db.pool(), json!({"max_workflows": 100})).await,
    );
    for bulk in [false, true] {
        let flow = Flow::new(&app, &t, &[("a", "qa", &[]), ("b", "qb", &[])]).await;
        let a = dead_letter(&db, &app, &t, "qa").await;
        // Holds the retry after it has changed the job, where it deletes the copy that
        // a server of an older version left.
        let copy = "INSERT INTO dead_letter_queue \
                        (job_id, organization_id, queue_name, reason, original_payload) \
                    SELECT id, organization_id, queue_name, 'failed', payload FROM jobs WHERE id = $1";
        exec(db.pool(), copy, &a).await;
        let mut hold = db.pool().begin().await.unwrap();
        sqlx::query("SELECT 1 FROM dead_letter_queue WHERE job_id = $1 FOR UPDATE")
            .bind(&a)
            .execute(&mut *hold)
            .await
            .unwrap();
        let (uri, body) = if bulk {
            let body = Some(json!({"job_ids": [a]}));
            ("/api/v1/jobs/dlq/retry".to_string(), body)
        } else {
            (format!("/api/v1/jobs/{a}/retry"), None)
        };
        let (retrying, key) = (app.clone(), t.key.clone());
        let retry = tokio::spawn(async move { call(&retrying, "POST", &uri, &key, body).await });
        blocked_or_done(db.pool(), &retry).await;
        let (cancelling, key) = (app.clone(), t.key.clone());
        let uri = format!("{}/cancel", flow.uri());
        let cancel = tokio::spawn(async move { call(&cancelling, "POST", &uri, &key, None).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        hold.rollback().await.unwrap();
        let retried = retry.await.unwrap();
        let (status, body) = cancel.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(flow.state(db.pool()).await.starts_with("cancelled|"));
        let left = text(db.pool(), JOB_STATUS, &a).await;
        assert!(
            left == "cancelled" || left == "deadletter",
            "bulk {bulk}: the step is {left}, the retry was {retried:?}"
        );
    }
}

// ---- dependencies ----

/// A job that runs does not wait any more, whatever is added to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dependency_can_only_be_added_to_a_job_that_waits() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let mut ids = Vec::new();
    for queue in ["parent", "waits", "runs"] {
        let new = Some(json!({"queue_name": queue, "payload": {}}));
        let (_, job) = call(&app, "POST", "/api/v1/jobs", &t.key, new).await;
        ids.push(job["id"].as_str().unwrap().to_string());
    }
    let add = |job: &str, mode: &str| {
        let body = json!({"depends_on": [ids[0]], "dependency_mode": mode});
        let (app, key) = (app.clone(), t.key.clone());
        let uri = format!("/api/v1/jobs/{job}/dependencies");
        async move { call(&app, "POST", &uri, &key, Some(body)).await }
    };
    let (status, body) = add(&ids[1], "all").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let runs = claim(&app, &t, "runs").await;
    let (status, body) = add(&ids[2], "all").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    settle(&app, &t, "complete", &runs).await;
    let (status, body) = add(&ids[2], "all").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let edges = "SELECT COUNT(*)::TEXT FROM job_dependencies WHERE job_id = $1";
    assert_eq!(text(db.pool(), edges, &ids[2]).await, "0");

    // One that is deleted while the call waits for it.
    let mut deletion = db.pool().begin().await.unwrap();
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(&ids[0])
        .execute(&mut *deletion)
        .await
        .unwrap();
    let new = Some(json!({"queue_name": "waits", "payload": {}}));
    let (_, job) = call(&app, "POST", "/api/v1/jobs", &t.key, new).await;
    let late = tokio::spawn(add(job["id"].as_str().unwrap(), "all"));
    blocked_or_done(db.pool(), &late).await;
    deletion.commit().await.unwrap();
    let (status, body) = late.await.unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Deleting a job stamped its finished children, and their retention, the age for
/// a purge and the failures of the last day counted from that moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_parent_does_not_make_its_children_young() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), json!({})).await;
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, payload, status, parent_job_id, dependencies_met) VALUES \
         ('parent', $1, 'q', '{}', 'completed', NULL, TRUE), \
         ('dead', $1, 'q', '{}', 'deadletter', 'parent', TRUE), \
         ('open', $1, 'q', '{}', 'deadletter', NULL, TRUE), \
         ('waits', $1, 'q', '{}', 'pending', 'open', FALSE)",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::raw_sql(
        "ALTER TABLE jobs DISABLE TRIGGER jobs_updated_at; \
         UPDATE jobs SET updated_at = NOW() - INTERVAL '2 days'; \
         ALTER TABLE jobs ENABLE TRIGGER jobs_updated_at",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let old = "SELECT (updated_at < NOW() - INTERVAL '1 day')::TEXT FROM jobs WHERE id = $1";
    exec(db.pool(), "DELETE FROM jobs WHERE id = $1", "parent").await;
    assert_eq!(text(db.pool(), old, "dead").await, "true");
    let sql = "UPDATE jobs SET priority = 1 WHERE id = $1";
    exec(db.pool(), sql, "dead").await;
    assert_eq!(text(db.pool(), old, "dead").await, "false", "a real change");

    // A job that is cancelled because the one it waited for was deleted says so
    // in its history, whoever deleted it.
    exec(db.pool(), "DELETE FROM jobs WHERE id = $1", "open").await;
    assert_eq!(text(db.pool(), JOB_STATUS, "waits").await, "cancelled");
    let events = "SELECT STRING_AGG(event_type, ',') FROM job_history WHERE job_id = $1";
    assert_eq!(text(db.pool(), events, "waits").await, "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_cancelled_by_a_queue_deletion_has_one_history_row() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let flow = Flow::new(&app, &t, &[("a", "qa", &[]), ("b", "qb", &["a"])]).await;
    let delete = "/api/v1/queues/qa?delete_jobs=true";
    call(&app, "DELETE", delete, &t.key, None).await;
    let events = "SELECT STRING_AGG(event_type, ',') FROM job_history WHERE job_id = $1";
    let b = flow.step("b");
    assert_eq!(text(db.pool(), JOB_STATUS, b).await, "cancelled");
    assert_eq!(text(db.pool(), events, b).await, "cancelled");
}

// ---- what a key sees ----

/// Once the jobs of a workflow were gone, a key for any other queue could read
/// and cancel it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scoped_key_does_not_see_emptied_workflows_of_other_queues() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let flow = Flow::new(&app, &t, &[("a", "mine", &[]), ("b", "mine", &[])]).await;
    let mixed = Flow::new(&app, &t, &[("a", "mine", &[]), ("b", "other", &[])]).await;
    let mine = key(db.pool(), &t.org, &["mine"]).await;
    let other = key(db.pool(), &t.org, &["other"]).await;
    let delete = "/api/v1/queues/mine?delete_jobs=true";
    call(&app, "DELETE", delete, &t.key, None).await;
    let listed = |key: String| {
        let app = app.clone();
        async move {
            let (_, list) = call(&app, "GET", "/api/v1/workflows", &key, None).await;
            let id = |w: &Value| w["id"].as_str().unwrap().to_string();
            let mut ids: Vec<String> = list.as_array().unwrap().iter().map(id).collect();
            ids.sort();
            ids
        }
    };
    assert_eq!(listed(other.clone()).await, Vec::<String>::new());
    assert_eq!(listed(mine.clone()).await, vec![flow.id.clone()]);
    assert_eq!(listed(t.key.clone()).await.len(), 2);
    for uri in [flow.uri(), mixed.uri()] {
        let (status, body) = call(&app, "GET", &uri, &other, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let cancel = format!("{uri}/cancel");
        let (status, body) = call(&app, "POST", &cancel, &other, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    // A filter that means nothing gave the whole list.
    let list = "/api/v1/workflows?status=Running";
    let (status, body) = call(&app, "GET", list, &t.key, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    for (limit, more) in [(1, "true"), (2, "false")] {
        let uri = format!("/api/v1/workflows?limit={limit}");
        let (_, headers, list) = full_call(&app, "GET", &uri, &t.key, None).await;
        assert_eq!(list.as_array().unwrap().len(), limit);
        assert_eq!(headers.get("x-has-more").unwrap(), more);
    }
}

// ---- queues and workers ----

/// The list was cut before the key's queues were looked for, and left out queues
/// that only a schedule uses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_queue_is_listed() {
    let db = TestDatabase::new().await;
    let (app, t) = (
        app(&db),
        tenant(db.pool(), json!({"max_queues": 1000})).await,
    );
    sqlx::query(
        "INSERT INTO queue_config (id, organization_id, queue_name, enabled) \
         SELECT gen_random_uuid()::TEXT, $1, 'a' || g, g <> 7 FROM generate_series(100, 220) g",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    let new = Some(json!({"queue_name": "zeta", "payload": {}}));
    call(&app, "POST", "/api/v1/jobs", &t.key, new).await;
    let new = json!({"name": "s", "cron_expression": "0 0 1 1 *", "queue_name": "zz-cron", "payload_template": {}});
    call(&app, "POST", "/api/v1/schedules", &t.key, Some(new)).await;
    let names = |list: &Value| -> Vec<String> {
        let name = |q: &Value| q["queue_name"].as_str().unwrap().to_string();
        list.as_array().unwrap().iter().map(name).collect()
    };
    let scoped = key(db.pool(), &t.org, &["zeta", "zz-cron"]).await;
    let (_, list) = call(&app, "GET", "/api/v1/queues", &scoped, None).await;
    assert_eq!(names(&list), ["zeta", "zz-cron"]);
    let (_, headers, first) = full_call(&app, "GET", "/api/v1/queues", &t.key, None).await;
    assert_eq!(names(&first).len(), 100);
    assert_eq!(headers.get("x-has-more").unwrap(), "true");
    let rest = "/api/v1/queues?limit=100&offset=100";
    let (_, headers, rest) = full_call(&app, "GET", rest, &t.key, None).await;
    assert_eq!(headers.get("x-has-more").unwrap(), "false");
    let mut all = names(&first);
    all.extend(names(&rest));
    assert_eq!(all.len(), 123);
    assert_eq!(all.last().unwrap(), "zz-cron");
    let (status, queue) = call(&app, "GET", "/api/v1/queues/zz-cron", &t.key, None).await;
    assert_eq!(status, StatusCode::OK, "{queue}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_says_the_same_however_it_is_switched() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    // Sixty letters of two bytes each: a queue that takes jobs.
    let name = "\u{44f}".repeat(60);
    let new = Some(json!({"queue_name": name, "payload": {}}));
    let (status, body) = call(&app, "POST", "/api/v1/jobs", &t.key, new).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let uri = format!("/api/v1/queues/{}", "%D1%8F".repeat(60));
    let pause = format!("{uri}/pause");
    let long = Some(json!({"reason": "x".repeat(501)}));
    let (status, body) = call(&app, "POST", &pause, &t.key, long).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let why = Some(json!({"reason": "why"}));
    let (status, body) = call(&app, "POST", &pause, &t.key, why).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let config = format!("{uri}/config");
    let switch = |on: bool| Some(json!({"enabled": on}));
    let (_, on) = call(&app, "PUT", &config, &t.key, switch(true)).await;
    assert_eq!(on["settings"], json!({}), "{on}");
    let (_, off) = call(&app, "PUT", &config, &t.key, switch(false)).await;
    assert_eq!(off["settings"]["paused"], true, "{off}");
    assert!(off["settings"]["paused_at"].is_string(), "{off}");
    // Again: it stays paused since then, for no given reason.
    let (_, again) = call(&app, "PUT", &config, &t.key, switch(false)).await;
    assert_eq!(again["settings"], off["settings"]);

    // What is left out stays, and null removes the limit.
    for (limit, stored) in [
        (json!({"rate_limit": 5}), json!(5)),
        (json!({}), json!(5)),
        (json!({"rate_limit": null}), json!(null)),
    ] {
        let (status, queue) = call(&app, "PUT", &config, &t.key, Some(limit)).await;
        assert_eq!((status, &queue["rate_limit"]), (StatusCode::OK, &stored));
    }
    let too_high = Some(json!({"rate_limit": 100_001}));
    let (status, body) = call(&app, "PUT", &config, &t.key, too_high).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A retry in its backoff waits too.
    let sql = "UPDATE jobs SET status = 'scheduled', scheduled_at = NOW() + INTERVAL '1 hour' \
               WHERE organization_id = $1";
    exec(db.pool(), sql, &t.org).await;
    let (_, stats) = call(&app, "GET", &format!("{uri}/stats"), &t.key, None).await;
    assert_eq!(stats["pending_jobs"], 0, "{stats}");
    assert_eq!(stats["scheduled_jobs"], 1, "{stats}");
}

/// A worker that had signed off came back with its next heartbeat, past the
/// plan's limit, and a heartbeat without a status ended a drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heartbeat_keeps_the_limit_and_the_status() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({"max_workers": 1})).await);
    let status_of = "SELECT status FROM workers WHERE id = $1";
    let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let post = |uri: String, body: Value| {
        let (app, key) = (app.clone(), t.key.clone());
        async move { call(&app, "POST", &uri, &key, Some(body)).await }
    };
    let beat = |id: uuid::Uuid, body: Value| post(format!("/api/v1/workers/{id}/heartbeat"), body);
    let register = |id: uuid::Uuid| {
        let body = json!({"queue_name": "q", "hostname": "h", "worker_id": id});
        post("/api/v1/workers/register".to_string(), body)
    };
    assert_eq!(register(first).await.0, StatusCode::CREATED);
    let (status, _) = beat(first, json!({"current_jobs": 1, "status": "draining"})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = beat(first, json!({"current_jobs": 1})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text(db.pool(), status_of, &first.to_string()).await,
        "draining"
    );
    post(format!("/api/v1/workers/{first}/deregister"), json!({})).await;
    assert_eq!(register(second).await.0, StatusCode::CREATED);

    let (status, body) = beat(first, json!({"current_jobs": 0, "status": "healthy"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        text(db.pool(), status_of, &first.to_string()).await,
        "offline",
        "there is no room for it"
    );
    post(format!("/api/v1/workers/{second}/deregister"), json!({})).await;
    beat(first, json!({"current_jobs": 0})).await;
    assert_eq!(
        text(db.pool(), status_of, &first.to_string()).await,
        "healthy"
    );
}

// ---- giving a job back ----

/// A worker that stops had to fail a job it could not finish, which cost a retry
/// and a backoff, or to leave it until its lease ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_can_give_a_job_back() {
    let db = TestDatabase::new().await;
    let (app, t) = (app(&db), tenant(db.pool(), json!({})).await);
    let service = grpc_service(&db);
    for n in 0..2 {
        let new = Some(json!({"queue_name": "q", "payload": {"n": n}, "max_retries": 0}));
        call(&app, "POST", "/api/v1/jobs", &t.key, new).await;
    }
    let state =
        "SELECT CONCAT_WS('|', status, retry_count, assigned_worker_id, lease_id, last_error) \
                 FROM jobs WHERE id = $1";
    let release = |job: &(String, String), worker: &str| {
        let (app, key) = (app.clone(), t.key.clone());
        let body = json!({"worker_id": worker, "lease_id": job.1});
        let uri = format!("/api/v1/jobs/{}/release", job.0);
        async move { call(&app, "POST", &uri, &key, Some(body)).await }
    };
    let first = claim(&app, &t, "q").await;
    let (status, body) = release(&first, "somebody else").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = release(&first, WORKER).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(text(db.pool(), state, &first.0).await, "pending|0");
    // It is no longer this worker's, whatever it asks for.
    let (status, body) = release(&first, WORKER).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "LEASE_EXPIRED", "{body}");
    let late = json!({"worker_id": WORKER, "lease_id": first.1});
    let uri = format!("/api/v1/jobs/{}/complete", first.0);
    let (status, _) = call(&app, "POST", &uri, &t.key, Some(late)).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Its old place in the queue, and all of its tries.
    let again = claim(&app, &t, "q").await;
    assert_eq!(again.0, first.0);
    let request = ReleaseRequest {
        job_id: again.0.clone(),
        worker_id: WORKER.into(),
        lease_id: again.1.clone(),
    };
    let answer = service.release(grpc(&t.key, request.clone())).await;
    assert!(answer.unwrap().into_inner().success);
    let repeated = service.release(grpc(&t.key, request)).await.unwrap_err();
    assert_eq!(repeated.code(), tonic::Code::FailedPrecondition);
    let events =
        "SELECT STRING_AGG(event_type, ',' ORDER BY created_at) FROM job_history WHERE job_id = $1";
    assert_eq!(
        text(db.pool(), events, &first.0).await,
        "processing,released,processing,released"
    );

    // In a cancelled workflow it does not wait again.
    let flow = Flow::new(&app, &t, &[("a", "wf", &[])]).await;
    let step = claim(&app, &t, "wf").await;
    let cancel = format!("{}/cancel", flow.uri());
    call(&app, "POST", &cancel, &t.key, None).await;
    let (status, _) = release(&step, WORKER).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text(db.pool(), JOB_STATUS, &step.0).await, "cancelled");
}
