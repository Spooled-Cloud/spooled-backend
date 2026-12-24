#![cfg(feature = "docker-tests")]
//! The life of one job over REST and gRPC: lease, settle, retry, expiry, the
//! caps on the way back into the queue, and the clock that decides about them.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use prost::Message;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tonic::{Code, Streaming};
use tower::ServiceExt;

use spooled_backend::api::{router, AppState};
use spooled_backend::config::{Environment, Settings};
use spooled_backend::db::Database;
use spooled_backend::grpc::proto::process_request::Request as Op;
use spooled_backend::grpc::proto::process_response::Response as Answer;
use spooled_backend::grpc::proto::queue_service_server::QueueService;
use spooled_backend::grpc::proto::{
    CompleteRequest, DequeueRequest, EnqueueRequest, FailRequest, ProcessRequest, ProcessResponse,
    RenewLeaseRequest, StreamJobsRequest,
};
use spooled_backend::grpc::services::QueueServiceImpl;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;
use spooled_backend::scheduler::Scheduler;
use spooled_backend::security::url_validator::set_url_policy_environment;

use common::TestDatabase;

const WORKER: &str = "worker-a";
const LEASE: &str = "lease-a";

struct Tenant {
    org_id: String,
    key: String,
}

async fn seed_tenant(pool: &PgPool, limits: Value) -> Tenant {
    let org_id = uuid::Uuid::new_v4().to_string();
    let slug = format!("life-{}", &org_id[..8]);
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at, settings, custom_limits, created_at, updated_at) \
         VALUES ($1, $2, $2, 'starter', $3, NOW(), '{\"webhook_token\": \"hook-token\"}'::JSONB, $4, NOW(), NOW())",
    )
    .bind(&org_id)
    .bind(&slug)
    .bind(format!("{slug}@example.com"))
    .bind(limits)
    .execute(pool)
    .await
    .expect("seed org");
    let key = seed_key(pool, &org_id, &[]).await;
    Tenant { org_id, key }
}

async fn seed_key(pool: &PgPool, org_id: &str, queues: &[&str]) -> String {
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues, is_active, created_at) \
         VALUES ($1, $2, $3, $4, $5, 'life', $6, TRUE, NOW())",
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

fn app_on(pool: Arc<PgPool>) -> Router {
    router(AppState::new(
        Database::from_pool(pool),
        None,
        Metrics::new(),
        Settings::load_for_testing(),
    ))
}

fn app(db: &TestDatabase) -> Router {
    app_on(Arc::clone(&db.pool))
}

fn scheduler(db: &TestDatabase) -> Scheduler {
    Scheduler::new(
        Arc::clone(&db.pool),
        None,
        Arc::new(Metrics::new()),
        Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 4)),
    )
}

/// More connections than the shared test pool has, with session `options`.
async fn own_pool(db: &TestDatabase, connections: u32, options: &[(&str, &str)]) -> Arc<PgPool> {
    let connect = (*db.pool.connect_options())
        .clone()
        .options(options.iter().copied());
    Arc::new(
        PgPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(Duration::from_secs(60))
            .connect_with(connect)
            .await
            .expect("own pool"),
    )
}

/// The database clock moved by `offset`, for the sessions of the pool only.
async fn shifted_clock(db: &TestDatabase, offset: &str) -> Arc<PgPool> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA shifted; \
         CREATE FUNCTION shifted.now() RETURNS TIMESTAMPTZ LANGUAGE sql STABLE \
         AS $$ SELECT pg_catalog.now() + INTERVAL '{offset}' $$;"
    )))
    .execute(db.pool())
    .await
    .unwrap();
    own_pool(db, 5, &[("search_path", "shifted,pg_catalog,public")]).await
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let req = match body {
        Some(b) => req
            .header("Content-Type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.expect("request");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
    };
    (status, json)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {key}");
    send(app, method, uri, &[("Authorization", &auth)], body).await
}

async fn post(app: &Router, uri: &str, key: &str, body: Value) -> (StatusCode, Value) {
    call(app, "POST", uri, key, Some(body)).await
}

/// A job row; a `processing` one is held by `worker-a` under `lease-a`.
async fn insert_job(pool: &PgPool, org_id: &str, queue: &str, status: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    insert_job_as(pool, org_id, &id, queue, status, None).await;
    id
}

async fn insert_job_as(
    pool: &PgPool,
    org_id: &str,
    id: &str,
    queue: &str,
    status: &str,
    workflow: Option<&str>,
) {
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, payload, status, workflow_id, max_retries, \
                           assigned_worker_id, lease_id, lease_expires_at, lease_duration_secs, started_at, \
                           last_error, created_at, updated_at) \
         VALUES ($1, $2, $3, '{}'::JSONB, $4, $5, 3, \
                 CASE WHEN $4 = 'processing' THEN $6 END, \
                 CASE WHEN $4 = 'processing' THEN $7 END, \
                 CASE WHEN $4 = 'processing' THEN NOW() + INTERVAL '10 minutes' END, \
                 CASE WHEN $4 = 'processing' THEN 600 END, \
                 CASE WHEN $4 IN ('processing', 'deadletter') THEN NOW() - INTERVAL '1 minute' END, \
                 CASE WHEN $4 = 'deadletter' THEN 'boom' END, \
                 NOW() - INTERVAL '2 minutes', NOW())",
    )
    .bind(id)
    .bind(org_id)
    .bind(queue)
    .bind(status)
    .bind(workflow)
    .bind(WORKER)
    .bind(LEASE)
    .execute(pool)
    .await
    .expect("seed job");
}

async fn insert_workflow(pool: &PgPool, org_id: &str, status: &str, total: i32) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO workflows (id, organization_id, name, status, total_jobs, created_at, started_at) \
         VALUES ($1, $2, 'flow', $3, $4, NOW(), NOW())",
    )
    .bind(&id)
    .bind(org_id)
    .bind(status)
    .bind(total)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// `child` waits for `parent`.
async fn depend(pool: &PgPool, child: &str, parent: &str) {
    sqlx::query("INSERT INTO job_dependencies (job_id, depends_on_job_id) VALUES ($1, $2)")
        .bind(child)
        .bind(parent)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET dependencies_met = FALSE WHERE id = $1")
        .bind(child)
        .execute(pool)
        .await
        .unwrap();
}

async fn exec(pool: &PgPool, sql: &'static str, id: &str) {
    sqlx::query(sql).bind(id).execute(pool).await.expect(sql);
}

async fn status_of(pool: &PgPool, id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT status FROM jobs WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn text_of(pool: &PgPool, sql: &'static str, id: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten()
}

async fn count(pool: &PgPool, sql: &'static str, id: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

const ACTIVE: &str = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1 \
                      AND status IN ('pending', 'scheduled', 'processing')";

async fn events_of(pool: &PgPool, job_id: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT event_type FROM job_history WHERE job_id = $1 ORDER BY created_at")
        .bind(job_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Wait until a session of this test database waits for a lock, or `task` ended.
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
    panic!("the request neither waited for the lock nor finished");
}

// ---- gRPC ----

fn grpc_on(pool: Arc<PgPool>) -> QueueServiceImpl {
    QueueServiceImpl::new(
        Arc::clone(&pool),
        Arc::new(Metrics::new()),
        None,
        Arc::new(OutgoingWebhookService::new((*pool).clone(), 1, 4)),
        spooled_backend::config::QueueSettings {
            default_max_retries: 3,
            default_timeout_secs: 300,
            max_payload_size_bytes: 1024 * 1024,
        },
        false,
        spooled_backend::config::WorkerSettings {
            heartbeat_interval_secs: 10,
            lease_duration_secs: 30,
            grpc_default_lease_duration_secs: 300,
            max_concurrency: 10,
            fallback_poll_interval_secs: 5,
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
    let stream = service
        .process_jobs(grpc(key, streaming))
        .await
        .expect("process_jobs")
        .into_inner();
    let mut answers = tokio::time::timeout(Duration::from_secs(60), stream.collect::<Vec<_>>())
        .await
        .expect("the ProcessJobs stream ends");
    assert_eq!(answers.len(), 1);
    answers
        .remove(0)
        .expect("in-band answer")
        .response
        .expect("a response")
}

fn error_code(answer: Answer) -> String {
    match answer {
        Answer::Error(e) => e.code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn complete_req(job: &str, lease: &str) -> CompleteRequest {
    CompleteRequest {
        job_id: job.to_string(),
        worker_id: WORKER.to_string(),
        lease_id: lease.to_string(),
        ..Default::default()
    }
}

fn fail_req(job: &str, lease: &str, error: &str) -> FailRequest {
    FailRequest {
        job_id: job.to_string(),
        worker_id: WORKER.to_string(),
        lease_id: lease.to_string(),
        error: error.to_string(),
        ..Default::default()
    }
}

fn renew_req(job: &str, lease: &str, secs: i32) -> RenewLeaseRequest {
    RenewLeaseRequest {
        job_id: job.to_string(),
        worker_id: WORKER.to_string(),
        lease_id: lease.to_string(),
        extension_secs: secs,
    }
}

fn dequeue_req(queue: &str, batch: i32) -> DequeueRequest {
    DequeueRequest {
        queue_name: queue.to_string(),
        worker_id: WORKER.to_string(),
        lease_duration_secs: 60,
        batch_size: batch,
    }
}

fn text_struct(key: &str, text: &str) -> prost_types::Struct {
    prost_types::Struct {
        fields: [(
            key.to_string(),
            prost_types::Value {
                kind: Some(prost_types::value::Kind::StringValue(text.to_string())),
            },
        )]
        .into_iter()
        .collect(),
    }
}

/// The three ways to settle a job.
#[derive(Clone, Copy, Debug)]
enum Via {
    Rest,
    Unary,
    Stream,
}

async fn settle(
    app: Router,
    svc: QueueServiceImpl,
    key: String,
    via: Via,
    id: String,
    ok: bool,
) -> String {
    let done = match (via, ok) {
        (Via::Rest, _) => {
            let (op, body) = if ok {
                ("complete", json!({"worker_id": WORKER, "lease_id": LEASE}))
            } else {
                (
                    "fail",
                    json!({"worker_id": WORKER, "lease_id": LEASE, "error": "no"}),
                )
            };
            let (status, body) = post(&app, &format!("/api/v1/jobs/{id}/{op}"), &key, body).await;
            if status == StatusCode::OK {
                Ok(())
            } else {
                Err(format!("{status} {body}"))
            }
        }
        (Via::Unary, true) => svc
            .complete(grpc(&key, complete_req(&id, LEASE)))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
        (Via::Unary, false) => svc
            .fail(grpc(&key, fail_req(&id, LEASE, "no")))
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
        (Via::Stream, _) => {
            let op = if ok {
                Op::Complete(complete_req(&id, LEASE))
            } else {
                Op::Fail(fail_req(&id, LEASE, "no"))
            };
            match process(&svc, &key, op).await {
                Answer::Error(e) => Err(format!("{}: {}", e.code, e.message)),
                _ => Ok(()),
            }
        }
    };
    done.err().unwrap_or_default()
}

// ---- outgoing webhooks ----

type Received = Arc<Mutex<Vec<Value>>>;

/// A receiver, registered for `events` of the organization.
async fn receive(pool: &PgPool, org_id: &str, events: &[&str]) -> Received {
    // A receiver on this machine is refused under the production policy, which
    // applies until an app is built, and a test of the scheduler builds none.
    set_url_policy_environment(&Environment::Development);
    let received = Received::default();
    let shared = received.clone();
    let app = Router::new().fallback(move |body: String| {
        let shared = shared.clone();
        async move {
            shared
                .lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap());
            StatusCode::OK
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    sqlx::query(
        "INSERT INTO outgoing_webhooks (organization_id, name, url, events) VALUES ($1, 'life', $2, $3)",
    )
    .bind(org_id)
    .bind(url)
    .bind(events.iter().map(|e| e.to_string()).collect::<Vec<_>>())
    .execute(pool)
    .await
    .unwrap();
    received
}

/// The `data` of the first delivery, waiting for it.
async fn delivered(received: &Received) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(body) = received.lock().unwrap().first() {
            return body["data"].clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no webhook delivery arrived");
}

// ---- a lost lease ----

/// What can have happened to a job after `worker-a` lost its lease.
const AFTER_THE_LOSS: [&str; 4] = ["expired", "requeued", "claimed by another", "finished"];

async fn lose_the_lease(db: &TestDatabase, org_id: &str, state: &str) -> String {
    let id = insert_job(db.pool(), org_id, "lost", "processing").await;
    exec(
        db.pool(),
        "UPDATE jobs SET lease_expires_at = NOW() - INTERVAL '1 second' WHERE id = $1",
        &id,
    )
    .await;
    if state != "expired" {
        scheduler(db).recover_expired_leases().await.unwrap();
        assert_eq!(status_of(db.pool(), &id).await.unwrap(), "pending");
    }
    if state == "claimed by another" || state == "finished" {
        exec(
            db.pool(),
            "UPDATE jobs SET status = 'processing', assigned_worker_id = 'worker-b', lease_id = 'lease-b', \
                    lease_expires_at = NOW() + INTERVAL '10 minutes' WHERE id = $1",
            &id,
        )
        .await;
    }
    if state == "finished" {
        exec(
            db.pool(),
            "UPDATE jobs SET status = 'completed', completed_at = NOW() WHERE id = $1",
            &id,
        )
        .await;
    }
    id
}

/// A worker that lost its job hears `409 LEASE_EXPIRED`, the only answer the
/// installed clients stop a handler on, whatever became of the job since.
#[tokio::test]
async fn a_lost_lease_is_a_409_over_rest() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app(&db);
    for state in AFTER_THE_LOSS {
        let id = lose_the_lease(&db, &t.org_id, state).await;
        for (op, extra) in [
            ("heartbeat", json!({})),
            ("complete", json!({"result": {"ok": true}})),
            ("fail", json!({"error": "late"})),
        ] {
            let mut body = json!({"worker_id": WORKER, "lease_id": LEASE});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let (status, answer) =
                post(&app, &format!("/api/v1/jobs/{id}/{op}"), &t.key, body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{state}, {op}: {answer}");
            assert_eq!(answer["code"], "LEASE_EXPIRED", "{state}, {op}: {answer}");
        }
        let ran_late = count(
            db.pool(),
            "SELECT COUNT(*) FROM jobs WHERE id = $1 AND (last_error = 'late' OR result IS NOT NULL)",
            &id,
        )
        .await;
        assert_eq!(ran_late, 0, "{state}: a stale worker wrote to the job");
    }
}

/// A job the last lease expiry dead-lettered answers the same way.
#[tokio::test]
async fn a_lease_lost_to_the_dead_letter_queue_is_a_409() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let id = insert_job(db.pool(), &t.org_id, "lost", "processing").await;
    exec(
        db.pool(),
        "UPDATE jobs SET lease_expires_at = NOW() - INTERVAL '1 second', retry_count = 3 WHERE id = $1",
        &id,
    )
    .await;
    scheduler(&db).recover_expired_leases().await.unwrap();
    assert_eq!(status_of(db.pool(), &id).await.unwrap(), "deadletter");
    let (status, answer) = post(
        &app(&db),
        &format!("/api/v1/jobs/{id}/complete"),
        &t.key,
        json!({"worker_id": WORKER, "lease_id": LEASE}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["code"], "LEASE_EXPIRED", "{answer}");
}

/// What is not a lost lease keeps its own answer.
#[tokio::test]
async fn unknown_foreign_and_finished_jobs_keep_their_answers() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let other = seed_tenant(db.pool(), json!({})).await;
    let scoped = seed_key(db.pool(), &t.org_id, &["elsewhere"]).await;
    let app = app(&db);
    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    let body = json!({"worker_id": WORKER, "lease_id": LEASE});
    let complete = format!("/api/v1/jobs/{id}/complete");

    let (status, answer) = post(&app, "/api/v1/jobs/nope/complete", &t.key, body.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    let (status, answer) = post(&app, &complete, &other.key, body.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "other tenant: {answer}");
    let (status, answer) = post(&app, &complete, &scoped, body.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "other queue: {answer}");

    let (status, answer) = post(&app, &complete, &t.key, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    // Another call under the lease that completed the job: not a lost lease.
    for op in ["fail", "heartbeat"] {
        let mut late = body.clone();
        late["error"] = json!("late");
        let (status, answer) = post(&app, &format!("/api/v1/jobs/{id}/{op}"), &t.key, late).await;
        assert_eq!(status, StatusCode::CONFLICT, "{op}: {answer}");
        assert_eq!(answer["code"], "CONFLICT", "{op}: {answer}");
        assert_eq!(
            answer["message"], "Job is already completed",
            "{op}: {answer}"
        );
    }
}

/// A worker whose answer got lost sends the same call again. It hears that the
/// job is settled, and nothing happens twice.
#[tokio::test]
async fn repeating_an_ack_that_landed_is_a_success() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let (app, svc) = (app(&db), grpc_on(Arc::clone(&db.pool)));
    let mut wrong = Vec::new();
    for via in [Via::Rest, Via::Unary, Via::Stream] {
        for (ok, retries, status, event) in [
            (true, 0, "completed", "completed"),
            (false, 0, "scheduled", "retry_scheduled"),
            (false, 3, "deadletter", "deadlettered"),
        ] {
            let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
            if retries == 3 {
                exec(
                    db.pool(),
                    "UPDATE jobs SET retry_count = 3 WHERE id = $1",
                    &id,
                )
                .await;
            }
            let again = || settle(app.clone(), svc.clone(), t.key.clone(), via, id.clone(), ok);
            let errors = [again().await, again().await, again().await];
            let row: (String, i32) =
                sqlx::query_as("SELECT status, retry_count FROM jobs WHERE id = $1")
                    .bind(&id)
                    .fetch_one(db.pool())
                    .await
                    .unwrap();
            let count = if status == "scheduled" { 1 } else { retries };
            let history = events_of(db.pool(), &id).await;
            if errors.iter().any(|e| !e.is_empty())
                || row != (status.to_string(), count)
                || history != [event]
            {
                wrong.push(format!("{via:?}, {status}: {errors:?} {row:?} {history:?}"));
            }

            // Another lease is a lost one, also on a settled job.
            let uri = format!("/api/v1/jobs/{id}/{}", if ok { "complete" } else { "fail" });
            let stale = json!({"worker_id": WORKER, "lease_id": "other", "error": "x"});
            let (code, answer) = post(&app, &uri, &t.key, stale).await;
            if code != StatusCode::CONFLICT || answer["code"] != "LEASE_EXPIRED" {
                wrong.push(format!("{via:?}, {status}, another lease: {code} {answer}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // The repeat says as well whether the job runs again.
    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    for _ in 0..2 {
        let answer = svc.fail(grpc(&t.key, fail_req(&id, LEASE, "x"))).await;
        assert!(answer.unwrap().into_inner().will_retry);
    }
    // Once the retry is claimed the lease is gone.
    exec(
        db.pool(),
        "UPDATE jobs SET status = 'processing', assigned_worker_id = 'worker-b', lease_id = 'lease-b', \
                lease_expires_at = NOW() + INTERVAL '10 minutes' WHERE id = $1",
        &id,
    )
    .await;
    let answer = svc.fail(grpc(&t.key, fail_req(&id, LEASE, "x"))).await;
    assert_eq!(answer.unwrap_err().code(), Code::FailedPrecondition);
}

#[tokio::test]
async fn a_lost_lease_is_a_failed_precondition_over_grpc() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let svc = grpc_on(Arc::clone(&db.pool));
    let known = [
        "Lease expired",
        "lease_id does not match the job's current lease; this worker no longer holds it",
    ];
    for state in AFTER_THE_LOSS {
        let id = lose_the_lease(&db, &t.org_id, state).await;
        let answers = [
            (
                "renew",
                svc.renew_lease(grpc(&t.key, renew_req(&id, LEASE, 30)))
                    .await
                    .err(),
            ),
            (
                "complete",
                svc.complete(grpc(&t.key, complete_req(&id, LEASE)))
                    .await
                    .err(),
            ),
            (
                "fail",
                svc.fail(grpc(&t.key, fail_req(&id, LEASE, "late")))
                    .await
                    .err(),
            ),
        ];
        for (op, status) in answers {
            let status = status.expect("a stale lease is refused");
            assert_eq!(
                status.code(),
                Code::FailedPrecondition,
                "{state}, {op}: {status}"
            );
            // The clients recognise the loss by these exact texts.
            assert!(known.contains(&status.message()), "{state}, {op}: {status}");
        }
        for (op, answer) in [
            (
                "renew",
                process(&svc, &t.key, Op::RenewLease(renew_req(&id, LEASE, 30))).await,
            ),
            (
                "complete",
                process(&svc, &t.key, Op::Complete(complete_req(&id, LEASE))).await,
            ),
            (
                "fail",
                process(&svc, &t.key, Op::Fail(fail_req(&id, LEASE, "late"))).await,
            ),
        ] {
            assert_eq!(
                error_code(answer),
                "LEASE_EXPIRED",
                "{state}, {op} in ProcessJobs"
            );
        }
    }
    let status = svc
        .complete(grpc(&t.key, complete_req("nope", LEASE)))
        .await
        .unwrap_err();
    assert_eq!(status.code(), Code::NotFound);
    let answer = process(&svc, &t.key, Op::Complete(complete_req("nope", LEASE))).await;
    assert_eq!(error_code(answer), "NOT_FOUND");
}

const LEASE_LEFT: &str =
    "SELECT ROUND(EXTRACT(EPOCH FROM (lease_expires_at - NOW())))::BIGINT FROM jobs WHERE id = $1";

/// A renewal that names no length keeps the length of the lease.
#[tokio::test]
async fn a_grpc_renewal_without_a_length_keeps_the_granted_one() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let svc = grpc_on(Arc::clone(&db.pool));
    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;

    svc.renew_lease(grpc(&t.key, renew_req(&id, LEASE, 0)))
        .await
        .unwrap();
    assert!(
        count(db.pool(), LEASE_LEFT, &id).await > 590,
        "600 s were granted"
    );
    let answer = process(&svc, &t.key, Op::RenewLease(renew_req(&id, LEASE, 0))).await;
    assert!(matches!(answer, Answer::RenewLease(_)), "{answer:?}");
    assert!(
        count(db.pool(), LEASE_LEFT, &id).await > 590,
        "600 s were granted"
    );

    svc.renew_lease(grpc(&t.key, renew_req(&id, LEASE, 60)))
        .await
        .unwrap();
    let left = count(db.pool(), LEASE_LEFT, &id).await;
    assert!(
        (50..=60).contains(&left),
        "an explicit length counts: {left}"
    );
    svc.renew_lease(grpc(&t.key, renew_req(&id, LEASE, 0)))
        .await
        .unwrap();
    let left = count(db.pool(), LEASE_LEFT, &id).await;
    assert!((50..=60).contains(&left), "and is the new length: {left}");
}

/// A worker busy in one long job proves over gRPC too that it is alive.
#[tokio::test]
async fn a_grpc_renewal_refreshes_the_worker() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let svc = grpc_on(Arc::clone(&db.pool));
    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    let silent = "UPDATE workers SET last_heartbeat = NOW() - INTERVAL '100 seconds' WHERE organization_id = $1";
    let age = "SELECT EXTRACT(EPOCH FROM (NOW() - last_heartbeat))::BIGINT FROM workers WHERE organization_id = $1";
    let (status, body) = post(
        &app(&db),
        "/api/v1/workers/register",
        &t.key,
        json!({"worker_id": WORKER, "queue_name": "q", "hostname": "h"}),
    )
    .await;
    assert!(status.is_success(), "{body}");

    exec(db.pool(), silent, &t.org_id).await;
    svc.renew_lease(grpc(&t.key, renew_req(&id, LEASE, 0)))
        .await
        .unwrap();
    assert!(count(db.pool(), age, &t.org_id).await < 50, "RenewLease");
    exec(db.pool(), silent, &t.org_id).await;
    process(&svc, &t.key, Op::RenewLease(renew_req(&id, LEASE, 0))).await;
    assert!(count(db.pool(), age, &t.org_id).await < 50, "ProcessJobs");
}

// ---- text the database refuses ----

const RESULT: &str = "SELECT result::TEXT FROM jobs WHERE id = $1";
const LAST_ERROR: &str = "SELECT last_error FROM jobs WHERE id = $1";

/// A result or an error text is stored without its NUL characters: refusing it
/// made the finished job run again until its retries were used up.
#[tokio::test]
async fn a_nul_in_a_result_or_an_error_does_not_stop_the_ack() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app(&db);
    let svc = grpc_on(Arc::clone(&db.pool));

    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    let (status, body) = post(
        &app,
        &format!("/api/v1/jobs/{id}/complete"),
        &t.key,
        // The last value is a backslash and "u0000", which is ordinary text.
        json!({"worker_id": WORKER, "lease_id": LEASE,
               "result": {"te\u{0}xt": ["a\u{0}b", {"deep": "\u{0}"}], "path": "c:\\u0000"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored: Value =
        serde_json::from_str(&text_of(db.pool(), RESULT, &id).await.unwrap()).unwrap();
    assert_eq!(
        stored,
        json!({"text": ["ab", {"deep": ""}], "path": "c:\\u0000"})
    );

    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    let (status, body) = post(
        &app,
        &format!("/api/v1/jobs/{id}/fail"),
        &t.key,
        json!({"worker_id": WORKER, "lease_id": LEASE, "error": "class@anonymous\u{0}/x.php"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        text_of(db.pool(), LAST_ERROR, &id).await.unwrap(),
        "class@anonymous/x.php"
    );

    let with_nul = |id: &str| CompleteRequest {
        result: Some(text_struct("te\u{0}xt", "a\u{0}b")),
        ..complete_req(id, LEASE)
    };
    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    svc.complete(grpc(&t.key, with_nul(&id))).await.unwrap();
    assert_eq!(
        text_of(db.pool(), RESULT, &id).await.unwrap(),
        r#"{"text": "ab"}"#
    );
    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    let answer = process(&svc, &t.key, Op::Complete(with_nul(&id))).await;
    assert!(matches!(answer, Answer::Complete(_)), "{answer:?}");

    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    svc.fail(grpc(&t.key, fail_req(&id, LEASE, "x\u{0}y")))
        .await
        .unwrap();
    assert_eq!(text_of(db.pool(), LAST_ERROR, &id).await.unwrap(), "xy");
    let id = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    let answer = process(&svc, &t.key, Op::Fail(fail_req(&id, LEASE, "\u{0}"))).await;
    assert!(matches!(answer, Answer::Fail(_)), "{answer:?}");
    assert_eq!(
        text_of(db.pool(), LAST_ERROR, &id).await.unwrap(),
        "Job failed"
    );
}

/// Text a caller sends to be stored is refused as invalid input, not answered
/// with a server error that asks for a repeat.
#[tokio::test]
async fn a_nul_in_a_request_is_invalid_input_over_rest() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app(&db);
    insert_job(db.pool(), &t.org_id, "q", "pending").await;
    let (status, worker) = post(
        &app,
        "/api/v1/workers/register",
        &t.key,
        json!({"queue_name": "q", "hostname": "h"}),
    )
    .await;
    assert!(status.is_success(), "{worker}");
    let step = |extra: Value| {
        let mut step = json!({"key": "a", "queue_name": "q", "payload": {}});
        step.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"name": "flow", "jobs": [step]})
    };
    let schedule = |extra: Value| {
        let mut body = json!({"name": "s", "queue_name": "q", "cron_expression": "0 0 * * *",
                              "payload_template": {}});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let n = "a\u{0}b";
    let cases = [
        (
            "POST",
            "/api/v1/jobs",
            json!({"queue_name": "q", "payload": {"t": n}}),
        ),
        (
            "POST",
            "/api/v1/jobs",
            json!({"queue_name": "q", "payload": {}, "idempotency_key": n}),
        ),
        (
            "POST",
            "/api/v1/jobs",
            json!({"queue_name": "q", "payload": {}, "parent_job_id": n}),
        ),
        (
            "POST",
            "/api/v1/jobs",
            json!({"queue_name": "q", "payload": {},
            "completion_webhook": "https://example.com/h", "completion_webhook_secret": n}),
        ),
        (
            "POST",
            "/api/v1/jobs/claim",
            json!({"queue_name": "q", "worker_id": n}),
        ),
        (
            "POST",
            "/api/v1/workflows",
            step(json!({"payload": {"t": n}})),
        ),
        ("POST", "/api/v1/workflows", step(json!({"key": n}))),
        (
            "POST",
            "/api/v1/workflows",
            json!({"name": n, "jobs": [{"key": "a", "queue_name": "q", "payload": {}}]}),
        ),
        (
            "POST",
            "/api/v1/schedules",
            schedule(json!({"payload_template": {"t": n}})),
        ),
        ("POST", "/api/v1/schedules", schedule(json!({"name": n}))),
        (
            "POST",
            "/api/v1/schedules",
            schedule(json!({"description": n})),
        ),
        (
            "POST",
            "/api/v1/schedules",
            schedule(json!({"tags": {"t": n}})),
        ),
        (
            "POST",
            "/api/v1/schedules",
            schedule(json!({"metadata": {"t": n}})),
        ),
        (
            "POST",
            "/api/v1/workers/register",
            json!({"queue_name": "q", "hostname": "h", "version": n}),
        ),
        (
            "POST",
            "/api/v1/workers/register",
            json!({"queue_name": "q", "hostname": "h", "metadata": {"t": n}}),
        ),
        ("POST", "/api/v1/queues/q/pause", json!({"reason": n})),
        (
            "PUT",
            "/api/v1/queues/q/config",
            json!({"settings": {"t": n}}),
        ),
        (
            "POST",
            "/api/v1/outgoing-webhooks",
            json!({"name": n, "url": "https://example.com/h", "events": ["job.created"]}),
        ),
        ("PUT", "/api/v1/organizations/ORG", json!({"name": n})),
        (
            "PUT",
            "/api/v1/organizations/ORG",
            json!({"settings": {"t": n}}),
        ),
    ];
    let mut wrong = Vec::new();
    for (method, uri, body) in cases {
        let uri = uri.replace("ORG", &t.org_id);
        let (status, answer) = call(&app, method, &uri, &t.key, Some(body.clone())).await;
        if status != StatusCode::BAD_REQUEST {
            wrong.push(format!("{method} {uri} {body}: {status} {answer}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // An existing schedule, changed.
    let (status, created) = post(&app, "/api/v1/schedules", &t.key, schedule(json!({}))).await;
    assert!(status.is_success(), "{created}");
    let uri = format!("/api/v1/schedules/{}", created["id"].as_str().unwrap());
    let (status, answer) = call(&app, "PUT", &uri, &t.key, Some(json!({"name": n}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");

    let webhook = format!("/api/v1/webhooks/{}/custom", t.org_id);
    for body in [
        json!({"queue_name": "q", "payload": {}, "idempotency_key": n}),
        json!({"queue_name": "q", "payload": {}, "event_type": n}),
    ] {
        let (status, answer) = send(
            &app,
            "POST",
            &webhook,
            &[("X-Webhook-Token", "hook-token")],
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {answer}");
    }

    // One bad key in a batch is that item's problem, not the batch's.
    let (status, answer) = post(
        &app,
        "/api/v1/jobs/bulk",
        &t.key,
        json!({"queue_name": "q", "jobs": [
            {"payload": {}, "idempotency_key": n}, {"payload": {}, "idempotency_key": "good"}
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["failed"][0]["index"], 0, "{answer}");
    assert_eq!(answer["succeeded"][0]["index"], 1, "{answer}");
}

#[tokio::test]
async fn a_nul_in_a_grpc_enqueue_is_an_invalid_argument() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let svc = grpc_on(Arc::clone(&db.pool));
    let plain = || EnqueueRequest {
        queue_name: "q".to_string(),
        ..Default::default()
    };
    for (what, request) in [
        (
            "payload",
            EnqueueRequest {
                payload: Some(text_struct("t", "a\u{0}b")),
                ..plain()
            },
        ),
        (
            "tags",
            EnqueueRequest {
                tags: [("t".to_string(), "a\u{0}".to_string())].into(),
                ..plain()
            },
        ),
        (
            "key",
            EnqueueRequest {
                idempotency_key: "a\u{0}b".to_string(),
                ..plain()
            },
        ),
    ] {
        let status = svc.enqueue(grpc(&t.key, request)).await.unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{what}: {status}");
    }
    let status = svc
        .dequeue(grpc(
            &t.key,
            DequeueRequest {
                worker_id: "w\u{0}".to_string(),
                ..dequeue_req("q", 1)
            },
        ))
        .await
        .err();
    assert_eq!(
        status.map(|s| s.code()),
        Some(Code::InvalidArgument),
        "worker id"
    );
    assert_eq!(count(db.pool(), ACTIVE, &t.org_id).await, 0);
}

// ---- expiry ----

const EXPIRE: &str = "UPDATE jobs SET expires_at = NOW() - INTERVAL '1 second' WHERE id = $1";
const EXPIRES_AT: &str = "SELECT expires_at::TEXT FROM jobs WHERE id = $1";

/// `expires_at` says until when a job may start. It deletes only jobs that
/// never did; one that already ran keeps its record.
#[tokio::test]
async fn expiry_removes_only_jobs_that_never_started() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let received = receive(db.pool(), &t.org_id, &["job.failed"]).await;
    let never = insert_job(db.pool(), &t.org_id, "q", "pending").await;
    let dead = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let waiting = insert_job(db.pool(), &t.org_id, "q", "scheduled").await;
    exec(
        db.pool(),
        "UPDATE jobs SET retry_count = 1, started_at = NOW() - INTERVAL '1 minute', last_error = 'boom', \
                scheduled_at = NOW() + INTERVAL '30 seconds' WHERE id = $1",
        &waiting,
    )
    .await;
    // Its last claim was given back undelivered, but an attempt has run.
    let released = insert_job(db.pool(), &t.org_id, "q", "pending").await;
    exec(
        db.pool(),
        "UPDATE jobs SET retry_count = 1 WHERE id = $1",
        &released,
    )
    .await;
    for id in [&never, &dead, &waiting, &released] {
        exec(db.pool(), EXPIRE, id).await;
    }

    scheduler(&db).cleanup_stale_workers().await.unwrap();

    assert_eq!(status_of(db.pool(), &never).await, None);
    assert_eq!(status_of(db.pool(), &dead).await.unwrap(), "deadletter");
    for id in [&waiting, &released] {
        // It can never be claimed again, so it must not stay active for ever.
        assert_eq!(
            status_of(db.pool(), id).await.as_deref(),
            Some("deadletter")
        );
        let rows = "SELECT COUNT(*) FROM dead_letter_queue WHERE job_id = $1";
        assert_eq!(count(db.pool(), rows, id).await, 1);
        assert_eq!(events_of(db.pool(), id).await, ["deadlettered"]);
        let error = text_of(db.pool(), LAST_ERROR, id).await.unwrap();
        assert!(error.contains("expired"), "{error}");
    }
    let event = delivered(&received).await;
    assert_eq!(event["status"], "deadletter", "{event}");
    // A second pass finds nothing left to do.
    scheduler(&db).cleanup_stale_workers().await.unwrap();
    assert_eq!(events_of(db.pool(), &waiting).await, ["deadlettered"]);
}

/// A retried job past its `expires_at` was answered with 200, could not be
/// claimed, and was deleted minutes later.
#[tokio::test]
async fn retrying_an_expired_job_makes_it_runnable_again() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app(&db);
    let single = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let bulk = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let flow = insert_workflow(db.pool(), &t.org_id, "failed", 2).await;
    let step = uuid::Uuid::new_v4().to_string();
    let next = uuid::Uuid::new_v4().to_string();
    insert_job_as(db.pool(), &t.org_id, &step, "q", "deadletter", Some(&flow)).await;
    insert_job_as(db.pool(), &t.org_id, &next, "q", "cancelled", Some(&flow)).await;
    depend(db.pool(), &next, &step).await;
    let reason =
        "UPDATE jobs SET last_error = 'Dependency job failed or was deadlettered' WHERE id = $1";
    exec(db.pool(), reason, &next).await;
    // A dependent of a single retry comes back with it, and has to be able to run.
    let child = insert_job(db.pool(), &t.org_id, "q", "cancelled").await;
    depend(db.pool(), &child, &single).await;
    exec(db.pool(), reason, &child).await;
    for id in [&single, &bulk, &step, &next, &child] {
        exec(db.pool(), EXPIRE, id).await;
    }

    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/v1/jobs/{single}/retry"),
        &t.key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post(
        &app,
        "/api/v1/jobs/dlq/retry",
        &t.key,
        json!({"job_ids": [bulk]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/v1/workflows/{flow}/retry"),
        &t.key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for id in [&single, &bulk, &step, &next, &child] {
        assert_eq!(status_of(db.pool(), id).await.unwrap(), "pending");
        assert_eq!(text_of(db.pool(), EXPIRES_AT, id).await, None);
    }
    scheduler(&db).cleanup_stale_workers().await.unwrap();
    let (status, body) = post(
        &app,
        "/api/v1/jobs/claim",
        &t.key,
        json!({"queue_name": "q", "worker_id": WORKER, "limit": 10}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["jobs"].as_array().unwrap().len(), 3, "{body}");
}

/// A deadline that is still ahead is the owner's and stays.
#[tokio::test]
async fn retrying_a_job_keeps_a_deadline_that_is_still_ahead() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let id = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let later = "UPDATE jobs SET expires_at = NOW() + INTERVAL '1 hour' WHERE id = $1";
    exec(db.pool(), later, &id).await;
    let before = text_of(db.pool(), EXPIRES_AT, &id).await;
    let (status, body) = call(
        &app(&db),
        "POST",
        &format!("/api/v1/jobs/{id}/retry"),
        &t.key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(text_of(db.pool(), EXPIRES_AT, &id).await, before);
}

// ---- caps on the way back into the queue ----

fn assert_quota(status: StatusCode, body: &Value, resource: &str) {
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "QUOTA_EXCEEDED", "{body}");
    assert_eq!(body["resource"], resource, "{body}");
}

/// Single and bulk retry follow one rule: a job that does not fit under
/// `max_active_jobs` stays in the dead-letter queue, whole.
#[tokio::test]
async fn a_retry_respects_the_active_jobs_cap_and_loses_nothing() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({"max_active_jobs": 3})).await;
    let app = app(&db);
    insert_job(db.pool(), &t.org_id, "q", "pending").await;
    insert_job(db.pool(), &t.org_id, "q", "processing").await;
    // `parent` brings its cancelled dependent back: two jobs, one free place.
    let parent = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let child = insert_job(db.pool(), &t.org_id, "q", "cancelled").await;
    depend(db.pool(), &child, &parent).await;
    exec(
        db.pool(),
        "UPDATE jobs SET last_error = 'Dependency job failed or was deadlettered' WHERE id = $1",
        &child,
    )
    .await;
    exec(
        db.pool(),
        "UPDATE jobs SET created_at = NOW() - INTERVAL '1 hour' WHERE id = $1",
        &parent,
    )
    .await;
    let retry = |id: &str| format!("/api/v1/jobs/{id}/retry");

    let (status, body) = call(&app, "POST", &retry(&parent), &t.key, None).await;
    assert_quota(status, &body, "active_jobs");
    assert_eq!(status_of(db.pool(), &parent).await.unwrap(), "deadletter");
    assert_eq!(
        text_of(db.pool(), LAST_ERROR, &parent).await.unwrap(),
        "boom"
    );
    assert_eq!(status_of(db.pool(), &child).await.unwrap(), "cancelled");

    // In bulk what fits goes, and the rest is named.
    let first = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let second = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    exec(
        db.pool(),
        "UPDATE jobs SET created_at = NOW() - INTERVAL '30 minutes' WHERE id = $1",
        &first,
    )
    .await;
    let (status, body) = post(
        &app,
        "/api/v1/jobs/dlq/retry",
        &t.key,
        json!({"queue_name": "q"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["retried_jobs"], json!([first]), "{body}");
    assert_eq!(body["skipped_jobs"], json!([parent, second]), "{body}");
    assert_eq!(status_of(db.pool(), &second).await.unwrap(), "deadletter");
    assert_eq!(count(db.pool(), ACTIVE, &t.org_id).await, 3);

    // Nothing fits: the cap's own answer.
    let (status, body) = post(
        &app,
        "/api/v1/jobs/dlq/retry",
        &t.key,
        json!({"queue_name": "q"}),
    )
    .await;
    assert_quota(status, &body, "active_jobs");
    let (status, body) = call(&app, "POST", &retry(&second), &t.key, None).await;
    assert_quota(status, &body, "active_jobs");

    // With room the parent and its dependent come back together.
    exec(
        db.pool(),
        "UPDATE jobs SET status = 'completed' WHERE organization_id = $1 AND status IN ('pending', 'processing')",
        &t.org_id,
    )
    .await;
    let (status, body) = call(&app, "POST", &retry(&parent), &t.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(status_of(db.pool(), &child).await.unwrap(), "pending");
}

#[tokio::test]
async fn a_workflow_retry_respects_the_active_jobs_cap() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({"max_active_jobs": 2})).await;
    let app = app(&db);
    let flow = insert_workflow(db.pool(), &t.org_id, "failed", 2).await;
    let mut steps = Vec::new();
    for _ in 0..2 {
        let id = uuid::Uuid::new_v4().to_string();
        insert_job_as(db.pool(), &t.org_id, &id, "q", "deadletter", Some(&flow)).await;
        steps.push(id);
    }
    let blocker = insert_job(db.pool(), &t.org_id, "q", "pending").await;
    let uri = format!("/api/v1/workflows/{flow}/retry");

    let (status, body) = call(&app, "POST", &uri, &t.key, None).await;
    assert_quota(status, &body, "active_jobs");
    for id in &steps {
        assert_eq!(status_of(db.pool(), id).await.unwrap(), "deadletter");
    }
    let state = "SELECT status FROM workflows WHERE id = $1";
    assert_eq!(text_of(db.pool(), state, &flow).await.unwrap(), "failed");

    exec(db.pool(), "DELETE FROM jobs WHERE id = $1", &blocker).await;
    let (status, body) = call(&app, "POST", &uri, &t.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(count(db.pool(), ACTIVE, &t.org_id).await, 2);
}

/// Parallel requests used to read the same count and all pass the cap.
#[tokio::test]
async fn parallel_enqueues_do_not_overshoot_the_active_jobs_cap() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({"max_active_jobs": 4})).await;
    let pool = own_pool(&db, 20, &[]).await;
    let app = app_on(Arc::clone(&pool));
    let svc = grpc_on(Arc::clone(&pool));
    // The queue exists, so no request waits for another at the queue cap.
    for _ in 0..3 {
        insert_job(db.pool(), &t.org_id, "q", "pending").await;
    }
    let one = json!({"queue_name": "q", "payload": {}});
    let mut tasks = Vec::new();
    for n in 0..12 {
        let (app, svc, key, org, one) = (
            app.clone(),
            svc.clone(),
            t.key.clone(),
            t.org_id.clone(),
            one.clone(),
        );
        tasks.push(tokio::spawn(async move {
            match n % 4 {
                0 => post(&app, "/api/v1/jobs", &key, one).await.0 == StatusCode::CREATED,
                1 => {
                    let batch = json!({"queue_name": "q", "jobs": [{"payload": {}}]});
                    post(&app, "/api/v1/jobs/bulk", &key, batch).await.0 == StatusCode::OK
                }
                2 => {
                    let headers = [("X-Webhook-Token", "hook-token")];
                    let uri = format!("/api/v1/webhooks/{org}/custom");
                    send(&app, "POST", &uri, &headers, Some(one)).await.0 == StatusCode::OK
                }
                _ => {
                    let request = EnqueueRequest {
                        queue_name: "q".to_string(),
                        ..Default::default()
                    };
                    svc.enqueue(grpc(&key, request)).await.is_ok()
                }
            }
        }));
    }
    let mut accepted = 0;
    for task in tasks {
        accepted += usize::from(task.await.unwrap());
    }
    assert_eq!(count(db.pool(), ACTIVE, &t.org_id).await, 4);
    assert_eq!(accepted, 1);
    let used: i64 = sqlx::query_scalar("SELECT get_daily_jobs($1)")
        .bind(&t.org_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(used, 1, "a refused job costs no daily quota");
}

/// A paused schedule holds no queue, so waking it up may open one.
#[tokio::test]
async fn a_paused_schedule_cannot_open_a_queue_over_the_cap() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({"max_queues": 1, "max_schedules": 5})).await;
    let app = app(&db);
    let used = insert_job(db.pool(), &t.org_id, "used", "pending").await;
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO schedules (id, organization_id, name, cron_expression, timezone, queue_name, payload_template, \
                                priority, max_retries, timeout_seconds, is_active, created_at, updated_at) \
         VALUES ($1, $2, 's', '0 0 * * *', 'UTC', 'fresh', '{}'::JSONB, 0, 3, 300, FALSE, NOW(), NOW())",
    )
    .bind(&id)
    .bind(&t.org_id)
    .execute(db.pool())
    .await
    .unwrap();
    let wake = [
        ("POST", format!("/api/v1/schedules/{id}/trigger"), None),
        ("POST", format!("/api/v1/schedules/{id}/resume"), None),
        (
            "PUT",
            format!("/api/v1/schedules/{id}"),
            Some(json!({"is_active": true})),
        ),
    ];
    for (method, uri, body) in &wake {
        let (status, answer) = call(&app, method, uri, &t.key, body.clone()).await;
        assert_quota(status, &answer, "queues");
    }
    let state = "SELECT is_active::TEXT FROM schedules WHERE id = $1";
    assert_eq!(text_of(db.pool(), state, &id).await.unwrap(), "false");
    assert_eq!(count(db.pool(), ACTIVE, &t.org_id).await, 1);
    let daily = "SELECT get_daily_jobs($1)";
    assert_eq!(count(db.pool(), daily, &t.org_id).await, 0);

    // With a free place all three work.
    exec(db.pool(), "DELETE FROM jobs WHERE id = $1", &used).await;
    for (method, uri, body) in &wake {
        let (status, answer) = call(&app, method, uri, &t.key, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{method} {uri}: {answer}");
    }
}

// ---- settling under load ----

/// Postgres stops one side of a deadlock. When that is a worker's finished
/// job, the server repeats the transaction instead of answering with an error.
#[tokio::test]
async fn settling_survives_being_the_deadlock_victim() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let pool = own_pool(&db, 10, &[]).await;
    let (app, svc) = (app_on(Arc::clone(&pool)), grpc_on(Arc::clone(&pool)));
    let mut wrong = Vec::new();
    for via in [Via::Rest, Via::Unary, Via::Stream] {
        for ok in [true, false] {
            let flow = insert_workflow(db.pool(), &t.org_id, "running", 2).await;
            let id = uuid::Uuid::new_v4().to_string();
            let next = uuid::Uuid::new_v4().to_string();
            insert_job_as(db.pool(), &t.org_id, &id, "q", "processing", Some(&flow)).await;
            insert_job_as(db.pool(), &t.org_id, &next, "q", "pending", Some(&flow)).await;
            exec(
                db.pool(),
                "UPDATE jobs SET retry_count = 3 WHERE id = $1",
                &id,
            )
            .await;
            depend(db.pool(), &next, &id).await;

            // The other side holds the workflow and then wants a job the
            // settling transaction holds.
            let mut other = db.pool().begin().await.unwrap();
            sqlx::query("SELECT 1 FROM workflows WHERE id = $1 FOR UPDATE")
                .bind(&flow)
                .execute(&mut *other)
                .await
                .unwrap();
            let task = tokio::spawn(settle(
                app.clone(),
                svc.clone(),
                t.key.clone(),
                via,
                id.clone(),
                ok,
            ));
            blocked_or_done(db.pool(), &task).await;
            sqlx::query("UPDATE jobs SET priority = 1 WHERE id = $1")
                .bind(if ok { &next } else { &id })
                .execute(&mut *other)
                .await
                .expect("the request waited first, so it is the victim");
            other.commit().await.unwrap();

            let error = task.await.unwrap();
            let status = status_of(db.pool(), &id).await.unwrap();
            let expected = if ok { "completed" } else { "deadletter" };
            if !error.is_empty() || status != expected {
                wrong.push(format!("{via:?}, ok {ok}: {status}, {error}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

async fn is_free(pool: &PgPool, sql: &'static str, id: &str) -> bool {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(sql).bind(id).execute(&mut *tx).await.is_ok()
}

/// Two steps with shared dependents lock them in one order.
#[tokio::test]
async fn a_completion_locks_its_dependents_in_id_order() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let parent = insert_job(db.pool(), &t.org_id, "q", "processing").await;
    // Stored in the opposite order.
    for id in ["b-second", "a-first"] {
        insert_job_as(db.pool(), &t.org_id, id, "q", "pending", None).await;
        depend(db.pool(), id, &parent).await;
    }
    let mut other = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM jobs WHERE id = 'a-first' FOR UPDATE")
        .execute(&mut *other)
        .await
        .unwrap();
    let app = app(&db);
    let task = tokio::spawn(settle(
        app,
        grpc_on(Arc::clone(&db.pool)),
        t.key.clone(),
        Via::Rest,
        parent.clone(),
        true,
    ));
    blocked_or_done(db.pool(), &task).await;
    let free = is_free(
        db.pool(),
        "SELECT 1 FROM jobs WHERE id = $1 FOR UPDATE NOWAIT",
        "b-second",
    )
    .await;
    other.rollback().await.unwrap();
    assert_eq!(task.await.unwrap(), "");
    assert!(free, "the second dependent was locked before the first");
    for id in ["a-first", "b-second"] {
        let met = "SELECT dependencies_met::TEXT FROM jobs WHERE id = $1";
        assert_eq!(text_of(db.pool(), met, id).await.unwrap(), "true");
    }
}

/// Cancelling a workflow takes the steps before the workflow, as a completion
/// does, so the two wait for each other in one direction only.
#[tokio::test]
async fn cancelling_a_workflow_locks_the_steps_first() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let flow = insert_workflow(db.pool(), &t.org_id, "running", 1).await;
    let step = uuid::Uuid::new_v4().to_string();
    insert_job_as(db.pool(), &t.org_id, &step, "q", "pending", Some(&flow)).await;
    let mut completion = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(&step)
        .execute(&mut *completion)
        .await
        .unwrap();
    let (app, key, uri) = (
        app(&db),
        t.key.clone(),
        format!("/api/v1/workflows/{flow}/cancel"),
    );
    let task = tokio::spawn(async move { call(&app, "POST", &uri, &key, None).await });
    blocked_or_done(db.pool(), &task).await;
    let free = is_free(
        db.pool(),
        "SELECT 1 FROM workflows WHERE id = $1 FOR UPDATE NOWAIT",
        &flow,
    )
    .await;
    completion.rollback().await.unwrap();
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        free,
        "the workflow was locked while a step was still waited for"
    );
    assert_eq!(status_of(db.pool(), &step).await.unwrap(), "cancelled");
}

/// Many steps of one workflow that finish together: every worker gets its 200.
#[tokio::test]
async fn parallel_completions_in_one_workflow_all_succeed() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let pool = own_pool(&db, 12, &[]).await;
    let (app, svc) = (app_on(Arc::clone(&pool)), grpc_on(Arc::clone(&pool)));
    let mut wrong = Vec::new();
    for _ in 0..6 {
        let flow = insert_workflow(db.pool(), &t.org_id, "running", 20).await;
        let mut parents = Vec::new();
        for _ in 0..8 {
            let id = uuid::Uuid::new_v4().to_string();
            insert_job_as(db.pool(), &t.org_id, &id, "q", "processing", Some(&flow)).await;
            parents.push(id);
        }
        let mut children = Vec::new();
        for _ in 0..12 {
            let id = uuid::Uuid::new_v4().to_string();
            insert_job_as(db.pool(), &t.org_id, &id, "q", "pending", Some(&flow)).await;
            children.push(id);
        }
        // Every other parent lists its dependents the other way round.
        for (m, parent) in parents.iter().enumerate() {
            for n in 0..12 {
                let child = if m % 2 == 0 { n } else { 11 - n };
                depend(db.pool(), &children[child], parent).await;
            }
        }
        let tasks: Vec<_> = parents
            .iter()
            .enumerate()
            .map(|(n, id)| {
                let via = [Via::Rest, Via::Unary, Via::Stream][n % 3];
                tokio::spawn(settle(
                    app.clone(),
                    svc.clone(),
                    t.key.clone(),
                    via,
                    id.clone(),
                    true,
                ))
            })
            .collect();
        for task in tasks {
            let error = task.await.unwrap();
            if !error.is_empty() {
                wrong.push(error);
            }
        }
        let blocked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE workflow_id = $1 AND status = 'pending' AND NOT dependencies_met",
        )
        .bind(&flow)
        .fetch_one(db.pool())
        .await
        .unwrap();
        if blocked > 0 {
            wrong.push(format!("{blocked} dependents still blocked"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The dependency sweep judges a parent whose retry is being committed by its
/// new state, so the dependents of a retried job stay in the queue.
#[tokio::test]
async fn the_dependency_sweep_waits_for_a_retry_in_flight() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    for link in ["dependency", "parent_job_id"] {
        let parent = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
        let child = insert_job(db.pool(), &t.org_id, "q", "pending").await;
        if link == "dependency" {
            depend(db.pool(), &child, &parent).await;
        } else {
            sqlx::query(
                "UPDATE jobs SET parent_job_id = $2, dependencies_met = FALSE WHERE id = $1",
            )
            .bind(&child)
            .bind(&parent)
            .execute(db.pool())
            .await
            .unwrap();
        }
        let mut retry = db.pool().begin().await.unwrap();
        sqlx::query("UPDATE jobs SET status = 'pending', last_error = NULL WHERE id = $1")
            .bind(&parent)
            .execute(&mut *retry)
            .await
            .unwrap();
        let sweeper = scheduler(&db);
        let task = tokio::spawn(async move { sweeper.update_job_dependencies().await });
        blocked_or_done(db.pool(), &task).await;
        retry.commit().await.unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(
            status_of(db.pool(), &child).await.unwrap(),
            "pending",
            "{link}"
        );

        // A parent that stays dead still takes its dependents with it.
        exec(
            db.pool(),
            "UPDATE jobs SET status = 'deadletter' WHERE id = $1",
            &parent,
        )
        .await;
        scheduler(&db).update_job_dependencies().await.unwrap();
        assert_eq!(
            status_of(db.pool(), &child).await.unwrap(),
            "cancelled",
            "{link}"
        );
    }
}

/// The events of a settled job are made from the settling statement itself. A
/// second read that failed, or came too late, sent `queue_name: "unknown"`.
#[tokio::test]
async fn the_events_of_a_settled_job_need_no_second_read() {
    let db = TestDatabase::new().await;
    let pool = own_pool(&db, 10, &[]).await;
    let (app, svc) = (app_on(Arc::clone(&pool)), grpc_on(Arc::clone(&pool)));
    // The row is gone as soon as the settling transaction commits.
    sqlx::raw_sql(
        "CREATE FUNCTION vanish() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN DELETE FROM jobs WHERE id = NEW.id; RETURN NULL; END $$; \
         CREATE CONSTRAINT TRIGGER vanish AFTER UPDATE ON jobs DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW WHEN (NEW.status IN ('completed', 'deadletter')) EXECUTE FUNCTION vanish();",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let mut wrong = Vec::new();
    for via in [Via::Rest, Via::Unary, Via::Stream] {
        for ok in [true, false] {
            let t = seed_tenant(db.pool(), json!({})).await;
            let event = if ok { "job.completed" } else { "job.failed" };
            let received = receive(db.pool(), &t.org_id, &[event]).await;
            let id = insert_job(db.pool(), &t.org_id, "mails", "processing").await;
            exec(
                db.pool(),
                "UPDATE jobs SET retry_count = 3 WHERE id = $1",
                &id,
            )
            .await;
            let error = settle(app.clone(), svc.clone(), t.key.clone(), via, id, ok).await;
            assert_eq!(error, "", "{via:?}, ok {ok}");
            let deadline = Instant::now() + Duration::from_secs(10);
            while received.lock().unwrap().is_empty() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let got = received
                .lock()
                .unwrap()
                .first()
                .cloned()
                .unwrap_or_default();
            if got["data"]["queue_name"] != "mails" {
                wrong.push(format!("{via:?}, ok {ok}: {got}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The sender of an inbound webhook repeats a delivery that got an error. The
/// job and the delivery log are one transaction, so the repeat makes no second job.
#[tokio::test]
async fn a_failed_inbound_delivery_leaves_no_job_behind() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app(&db);
    let uri = format!("/api/v1/webhooks/{}/custom", t.org_id);
    let headers = [("X-Webhook-Token", "hook-token")];
    let body = json!({"queue_name": "in", "payload": {"event": 1}});
    let jobs = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1";
    let daily = "SELECT get_daily_jobs($1)";
    sqlx::raw_sql("ALTER TABLE webhook_deliveries ADD CONSTRAINT broken CHECK (FALSE) NOT VALID")
        .execute(db.pool())
        .await
        .unwrap();
    let (status, answer) = send(&app, "POST", &uri, &headers, Some(body.clone())).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    assert_eq!(count(db.pool(), jobs, &t.org_id).await, 0);
    assert_eq!(count(db.pool(), daily, &t.org_id).await, 0);
    sqlx::raw_sql("ALTER TABLE webhook_deliveries DROP CONSTRAINT broken")
        .execute(db.pool())
        .await
        .unwrap();
    let (status, answer) = send(&app, "POST", &uri, &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(count(db.pool(), jobs, &t.org_id).await, 1);
    let log = "SELECT COUNT(*) FROM webhook_deliveries WHERE organization_id = $1";
    assert_eq!(count(db.pool(), log, &t.org_id).await, 1);
}

/// A repeated delivery creates nothing, so no cap may refuse it.
#[tokio::test]
async fn a_repeated_inbound_delivery_is_answered_at_the_cap() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(
        db.pool(),
        json!({"max_active_jobs": 1, "max_jobs_per_day": 1}),
    )
    .await;
    let app = app(&db);
    let uri = format!("/api/v1/webhooks/{}/custom", t.org_id);
    let headers = [("X-Webhook-Token", "hook-token")];
    let body = json!({"queue_name": "in", "payload": {}, "idempotency_key": "event-1"});
    let (status, first) = send(&app, "POST", &uri, &headers, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, again) = send(&app, "POST", &uri, &headers, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["job_id"], first["job_id"]);
    let duplicates = "SELECT COUNT(*) FROM webhook_deliveries WHERE organization_id = $1 AND status = 'duplicate'";
    assert_eq!(count(db.pool(), duplicates, &t.org_id).await, 1);
    let new = json!({"queue_name": "in", "payload": {}, "idempotency_key": "event-2"});
    let (status, refused) = send(&app, "POST", &uri, &headers, Some(new)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
}

// ---- the clock, and what is recorded about an attempt ----

/// Leases are judged by the database clock, so a claim and a backoff are
/// stamped by it too: with the application behind, a lease was born expired.
#[tokio::test]
async fn an_application_clock_that_is_behind_costs_no_lease() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app_on(shifted_clock(&db, "40 seconds").await);
    for _ in 0..2 {
        insert_job(db.pool(), &t.org_id, "q", "pending").await;
    }
    let (status, body) = post(
        &app,
        "/api/v1/jobs/claim",
        &t.key,
        json!({"queue_name": "q", "worker_id": WORKER, "lease_duration_secs": 30, "limit": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let jobs = body["jobs"].as_array().unwrap().clone();
    assert_eq!(jobs.len(), 2, "{body}");
    let ack = |job: &Value, extra: Value| {
        let mut body = json!({"worker_id": WORKER, "lease_id": job["lease_id"]});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let uri = |job: &Value, op: &str| format!("/api/v1/jobs/{}/{op}", job["id"].as_str().unwrap());
    let (status, answer) = post(
        &app,
        &uri(&jobs[0], "complete"),
        &t.key,
        ack(&jobs[0], json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, answer) = post(
        &app,
        &uri(&jobs[1], "fail"),
        &t.key,
        ack(&jobs[1], json!({"error": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let wait = "SELECT EXTRACT(EPOCH FROM (scheduled_at - (NOW() + INTERVAL '40 seconds')))::BIGINT FROM jobs WHERE id = $1";
    let wait = count(db.pool(), wait, jobs[1]["id"].as_str().unwrap()).await;
    assert!(
        (-5..=2).contains(&wait),
        "backoff on the database clock: {wait}"
    );
}

/// With the application ahead, a job was claimed before it was due.
#[tokio::test]
async fn an_application_clock_that_is_ahead_claims_nothing_early() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app_on(shifted_clock(&db, "-40 seconds").await);
    let id = insert_job(db.pool(), &t.org_id, "q", "scheduled").await;
    // Due in 25 s by the database's clock, 15 s ago by the application's.
    let due = "UPDATE jobs SET scheduled_at = NOW() - INTERVAL '15 seconds' WHERE id = $1";
    exec(db.pool(), due, &id).await;
    let claim = json!({"queue_name": "q", "worker_id": WORKER});
    let (status, body) = post(&app, "/api/v1/jobs/claim", &t.key, claim).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["jobs"], json!([]), "{body}");
}

const RAN_SINCE: &str =
    "SELECT EXTRACT(EPOCH FROM (NOW() - started_at))::BIGINT FROM jobs WHERE id = $1";

/// `started_at` is the start of the current attempt over gRPC as over REST, so
/// the processing time of a retried job leaves the waiting out.
#[tokio::test]
async fn a_grpc_claim_starts_a_new_attempt() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let svc = grpc_on(Arc::clone(&db.pool));
    let hour_ago =
        "UPDATE jobs SET retry_count = 1, started_at = NOW() - INTERVAL '1 hour' WHERE id = $1";
    for via in ["unary", "process", "stream"] {
        let id = insert_job(db.pool(), &t.org_id, via, "pending").await;
        exec(db.pool(), hour_ago, &id).await;
        match via {
            "unary" => {
                let jobs = svc
                    .dequeue(grpc(&t.key, dequeue_req(via, 1)))
                    .await
                    .unwrap();
                assert_eq!(jobs.into_inner().jobs.len(), 1);
            }
            "process" => {
                let answer = process(&svc, &t.key, Op::Dequeue(dequeue_req(via, 1))).await;
                assert!(matches!(answer, Answer::Job(_)), "{answer:?}");
            }
            _ => {
                let request = StreamJobsRequest {
                    queue_name: via.to_string(),
                    worker_id: WORKER.to_string(),
                    lease_duration_secs: 60,
                };
                let mut jobs = svc
                    .stream_jobs(grpc(&t.key, request))
                    .await
                    .unwrap()
                    .into_inner();
                let job = tokio::time::timeout(Duration::from_secs(60), jobs.next()).await;
                assert_eq!(job.unwrap().unwrap().unwrap().id, id);
            }
        }
        let since = count(db.pool(), RAN_SINCE, &id).await;
        assert!(since < 1800, "{via}: started {since} s ago");
    }
}

/// A claimed job that did not fit into the answer was never started.
#[tokio::test]
async fn a_claim_given_back_leaves_no_start_time() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let svc = grpc_on(Arc::clone(&db.pool));
    for _ in 0..4 {
        let id = insert_job(db.pool(), &t.org_id, "big", "pending").await;
        let fill =
            "UPDATE jobs SET payload = jsonb_build_object('t', repeat('x', 1000000)) WHERE id = $1";
        exec(db.pool(), fill, &id).await;
    }
    let jobs = svc
        .dequeue(grpc(&t.key, dequeue_req("big", 4)))
        .await
        .unwrap();
    assert_eq!(jobs.into_inner().jobs.len(), 3);
    let waiting: Vec<Option<DateTime<Utc>>> = sqlx::query_scalar(
        "SELECT started_at FROM jobs WHERE organization_id = $1 AND status = 'pending'",
    )
    .bind(&t.org_id)
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(waiting, vec![None]);
}

/// A bulk retry wakes the workers and tells the subscribers, as a single one does.
#[tokio::test]
async fn a_bulk_retry_announces_its_jobs() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let redis = common::TestRedis::new().await;
    let cache =
        spooled_backend::cache::RedisCache::connect(&spooled_backend::config::RedisSettings {
            url: redis.url.clone(),
            pool_size: 4,
        })
        .await
        .expect("connect redis");
    let state = AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        Some(cache.clone()),
        Metrics::new(),
        Settings::load_for_testing(),
    );
    let metrics = Arc::clone(&state.metrics);
    let app = router(state);
    let id = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let mut wake = cache
        .subscribe(&format!("org:{}:queue:q", t.org_id))
        .await
        .unwrap();
    let mut events = cache
        .subscribe(&format!("org:{}:events", t.org_id))
        .await
        .unwrap();
    let before = metrics.jobs_pending.get();

    let (status, body) = post(
        &app,
        "/api/v1/jobs/dlq/retry",
        &t.key,
        json!({"job_ids": [id]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(metrics.jobs_pending.get(), before + 1);
    let message = tokio::time::timeout(Duration::from_secs(10), async {
        wake.on_message().next().await
    })
    .await
    .expect("the queue's workers are woken")
    .unwrap();
    assert!(!message.get_payload::<String>().unwrap().is_empty());
    let message = tokio::time::timeout(Duration::from_secs(10), async {
        events.on_message().next().await
    })
    .await
    .expect("subscribers hear of the change")
    .unwrap();
    let event: Value = serde_json::from_str(&message.get_payload::<String>().unwrap()).unwrap();
    assert_eq!(event["type"], "JobStatusChange", "{event}");
    assert_eq!(event["data"]["job_id"], id.as_str(), "{event}");
    assert_eq!(event["data"]["old_status"], "deadletter", "{event}");
    assert_eq!(event["data"]["new_status"], "pending", "{event}");
}

#[tokio::test]
async fn a_bulk_item_for_later_is_announced_as_scheduled() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let received = receive(db.pool(), &t.org_id, &["job.created"]).await;
    let later = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let (status, body) = post(
        &app(&db),
        "/api/v1/jobs/bulk",
        &t.key,
        json!({"queue_name": "q", "jobs": [{"payload": {}, "scheduled_at": later}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(delivered(&received).await["status"], "scheduled");
}

/// A job claimed while its priority was being changed is not "changed".
#[tokio::test]
async fn a_priority_change_that_comes_too_late_says_so() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let id = insert_job(db.pool(), &t.org_id, "q", "pending").await;
    let mut claim = db.pool().begin().await.unwrap();
    sqlx::query("UPDATE jobs SET status = 'processing' WHERE id = $1")
        .bind(&id)
        .execute(&mut *claim)
        .await
        .unwrap();
    let (app, key, uri) = (
        app(&db),
        t.key.clone(),
        format!("/api/v1/jobs/{id}/priority"),
    );
    let task =
        tokio::spawn(
            async move { call(&app, "PUT", &uri, &key, Some(json!({"priority": 50}))).await },
        );
    blocked_or_done(db.pool(), &task).await;
    claim.commit().await.unwrap();
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let priority = "SELECT priority::BIGINT FROM jobs WHERE id = $1";
    assert_eq!(count(db.pool(), priority, &id).await, 0);
}

/// What a person or a sweep did to a job is part of its history.
#[tokio::test]
async fn retries_and_cancellations_are_in_the_history() {
    let db = TestDatabase::new().await;
    let t = seed_tenant(db.pool(), json!({})).await;
    let app = app(&db);
    let single = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let bulk = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let flow = insert_workflow(db.pool(), &t.org_id, "failed", 1).await;
    let step = uuid::Uuid::new_v4().to_string();
    insert_job_as(db.pool(), &t.org_id, &step, "q", "deadletter", Some(&flow)).await;
    let gone = insert_job(db.pool(), &t.org_id, "q", "pending").await;
    let open = insert_workflow(db.pool(), &t.org_id, "running", 1).await;
    let stopped = uuid::Uuid::new_v4().to_string();
    insert_job_as(db.pool(), &t.org_id, &stopped, "q", "pending", Some(&open)).await;
    let dead = insert_job(db.pool(), &t.org_id, "q", "deadletter").await;
    let swept = insert_job(db.pool(), &t.org_id, "q", "pending").await;
    depend(db.pool(), &swept, &dead).await;

    let uri = format!("/api/v1/jobs/{single}/retry");
    assert_eq!(
        call(&app, "POST", &uri, &t.key, None).await.0,
        StatusCode::OK
    );
    let body = json!({"job_ids": [bulk]});
    assert_eq!(
        post(&app, "/api/v1/jobs/dlq/retry", &t.key, body).await.0,
        StatusCode::OK
    );
    let uri = format!("/api/v1/workflows/{flow}/retry");
    assert_eq!(
        call(&app, "POST", &uri, &t.key, None).await.0,
        StatusCode::OK
    );
    for id in [&single, &bulk, &step] {
        assert_eq!(events_of(db.pool(), id).await, ["retried"]);
    }

    let uri = format!("/api/v1/jobs/{gone}");
    assert_eq!(
        call(&app, "DELETE", &uri, &t.key, None).await.0,
        StatusCode::NO_CONTENT
    );
    let uri = format!("/api/v1/workflows/{open}/cancel");
    assert_eq!(
        call(&app, "POST", &uri, &t.key, None).await.0,
        StatusCode::OK
    );
    scheduler(&db).update_job_dependencies().await.unwrap();
    for id in [&gone, &stopped, &swept] {
        assert_eq!(events_of(db.pool(), id).await, ["cancelled"]);
    }
}
