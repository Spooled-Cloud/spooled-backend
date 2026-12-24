#![cfg(feature = "docker-tests")]
//! A worker id belongs to its organization: `worker-1` works for everyone.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use spooled_backend::api::{router, AppState};
use spooled_backend::config::Settings;
use spooled_backend::db::Database;
use spooled_backend::grpc::proto::worker_service_server::WorkerService;
use spooled_backend::grpc::proto::{DeregisterRequest, HeartbeatRequest, RegisterWorkerRequest};
use spooled_backend::grpc::services::WorkerServiceImpl;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;

use common::TestDatabase;

struct Tenant {
    org_id: String,
    key: String,
}

async fn seed_tenant(pool: &sqlx::PgPool, plan: &str) -> Tenant {
    let org_id = uuid::Uuid::new_v4().to_string();
    let slug = format!("wi-{}", &org_id[..8]);
    sqlx::query("INSERT INTO organizations (id, name, slug, plan_tier) VALUES ($1, $2, $2, $3)")
        .bind(&org_id)
        .bind(&slug)
        .bind(plan)
        .execute(pool)
        .await
        .expect("seed org");
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues) \
         VALUES ($1, $2, $3, $4, $5, 'wi', ARRAY[]::TEXT[])",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&org_id)
    .bind(bcrypt::hash(&key, 4).expect("hash key"))
    .bind(key.chars().take(8).collect::<String>())
    .bind(spooled_backend::models::api_key_lookup_hash(&key))
    .execute(pool)
    .await
    .expect("seed key");
    Tenant { org_id, key }
}

fn app(db: &TestDatabase) -> Router {
    router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        None,
        Metrics::new(),
        Settings::load_for_testing(),
    ))
}

fn grpc_workers(db: &TestDatabase) -> WorkerServiceImpl {
    WorkerServiceImpl::new(
        Arc::clone(&db.pool),
        Arc::new(Metrics::new()),
        None,
        Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 4)),
        false,
        Settings::load_for_testing().worker,
    )
}

fn signed<T>(tenant: &Tenant, message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert("x-api-key", tenant.key.parse().unwrap());
    request
}

async fn call(
    app: &Router,
    tenant: &Tenant,
    verb: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(verb)
        .uri(format!("/api/v1{path}"))
        .header("Authorization", format!("Bearer {}", tenant.key));
    let body = match body {
        Some(body) => {
            request = request.header("Content-Type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .expect("an answer");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn register(app: &Router, tenant: &Tenant, id: &str, host: &str) -> (StatusCode, Value) {
    let worker = json!({"worker_id": id, "queue_name": "q", "hostname": host});
    call(app, tenant, "POST", "/workers/register", Some(worker)).await
}

/// (hostname, status, jobs done, jobs failed) of an organization's worker.
async fn worker(app: &Router, tenant: &Tenant, id: &str) -> (String, String, i64, i64) {
    let (status, body) = call(app, tenant, "GET", &format!("/workers/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], id, "the id that was registered: {body}");
    let (_, list) = call(app, tenant, "GET", "/workers", None).await;
    let row = list
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == id))
        .unwrap_or_else(|| panic!("{id} is in the list: {list}"));
    (
        body["hostname"].as_str().unwrap_or_default().to_string(),
        body["status"].as_str().unwrap_or_default().to_string(),
        row["jobs_processed"].as_i64().unwrap_or(-1),
        row["jobs_failed"].as_i64().unwrap_or(-1),
    )
}

/// Two customers copy the same example.
#[tokio::test]
async fn the_same_id_works_in_every_organization() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let first = seed_tenant(db.pool(), "free").await;
    let second = seed_tenant(db.pool(), "free").await;
    for (tenant, host) in [(&first, "host-a"), (&second, "host-b")] {
        let (status, body) = register(&app, tenant, "worker-1", host).await;
        assert_eq!(status, StatusCode::CREATED, "{host}: {body}");
        assert_eq!(body["id"], "worker-1");
    }
    assert_eq!(worker(&app, &first, "worker-1").await.0, "host-a");
    assert_eq!(worker(&app, &second, "worker-1").await.0, "host-b");

    // Each has one place on this plan: the same id again takes no second one.
    for tenant in [&first, &second] {
        let (status, body) = register(&app, tenant, "worker-1", "host-c").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = register(&app, tenant, "worker-2", "host-c").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    }

    // A job each. What one organization's worker does counts for that one only.
    let mut leases = Vec::new();
    for tenant in [&first, &second] {
        let job = json!({"queue_name": "q", "payload": {}});
        call(&app, tenant, "POST", "/jobs", Some(job)).await;
        let claim = json!({"queue_name": "q", "worker_id": "worker-1", "limit": 5});
        let (status, body) = call(&app, tenant, "POST", "/jobs/claim", Some(claim)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["jobs"].as_array().map(Vec::len), Some(1), "{body}");
        leases.push(body["jobs"][0].clone());
    }
    for (tenant, job, report) in [
        (&first, &leases[0], "complete"),
        (&second, &leases[1], "fail"),
    ] {
        let path = format!("/jobs/{}/{report}", job["id"].as_str().unwrap());
        let body = json!({"worker_id": "worker-1", "lease_id": job["lease_id"], "error": "no"});
        let (status, body) = call(&app, tenant, "POST", &path, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let (_, _, done, failed) = worker(&app, &first, "worker-1").await;
    assert_eq!((done, failed), (1, 0));
    let (_, _, done, failed) = worker(&app, &second, "worker-1").await;
    assert_eq!((done, failed), (0, 1));

    // Heartbeat and sign-off reach the caller's worker.
    let beat = json!({"status": "degraded", "current_jobs": 0});
    let (status, _) = call(
        &app,
        &second,
        "POST",
        "/workers/worker-1/heartbeat",
        Some(beat),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(worker(&app, &first, "worker-1").await.1, "healthy");
    assert_eq!(worker(&app, &second, "worker-1").await.1, "degraded");
    let (status, _) = call(&app, &first, "POST", "/workers/worker-1/deregister", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(worker(&app, &first, "worker-1").await.1, "offline");
    assert_eq!(worker(&app, &second, "worker-1").await.1, "degraded");
}

/// gRPC and REST name the same worker by the same id.
#[tokio::test]
async fn grpc_finds_a_worker_by_organization_and_id() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let grpc = grpc_workers(&db);
    let first = seed_tenant(db.pool(), "starter").await;
    let second = seed_tenant(db.pool(), "starter").await;
    let third = seed_tenant(db.pool(), "starter").await;
    for (tenant, host) in [(&first, "host-a"), (&second, "host-b")] {
        let request = RegisterWorkerRequest {
            queue_name: "q".to_string(),
            hostname: host.to_string(),
            worker_id: Some("worker-0".to_string()),
            ..Default::default()
        };
        let answer = grpc.register(signed(tenant, request)).await;
        let answer = answer.unwrap_or_else(|e| panic!("{host}: {e:?}"));
        assert_eq!(answer.into_inner().worker_id, "worker-0");
    }
    // Registered over gRPC, taken back over REST.
    let (status, body) = register(&app, &second, "worker-0", "host-c").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(worker(&app, &first, "worker-0").await.0, "host-a");
    assert_eq!(worker(&app, &second, "worker-0").await.0, "host-c");

    let beat = |worker_id: &str| HeartbeatRequest {
        worker_id: worker_id.to_string(),
        status: "draining".to_string(),
        ..Default::default()
    };
    let answer = grpc.heartbeat(signed(&second, beat("worker-0"))).await;
    let answer = answer.expect("a heartbeat").into_inner();
    assert!(answer.acknowledged && answer.should_drain, "{answer:?}");
    let answer = grpc.heartbeat(signed(&third, beat("worker-0"))).await;
    let answer = answer.expect("a heartbeat").into_inner();
    assert!(
        !answer.acknowledged,
        "a stranger has no such worker: {answer:?}"
    );
    assert_eq!(worker(&app, &first, "worker-0").await.1, "healthy");
    assert_eq!(worker(&app, &second, "worker-0").await.1, "draining");

    let request = DeregisterRequest {
        worker_id: "worker-0".to_string(),
    };
    let answer = grpc.deregister(signed(&second, request)).await;
    assert!(answer.expect("a sign-off").into_inner().success);
    assert_eq!(worker(&app, &first, "worker-0").await.1, "healthy");
    assert_eq!(worker(&app, &second, "worker-0").await.1, "offline");
}

/// The first registrations of one id arrive together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_organizations_can_take_one_id_at_the_same_moment() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let mut tenants = Vec::new();
    for _ in 0..8 {
        tenants.push(seed_tenant(db.pool(), "starter").await);
    }
    let answers = futures::future::join_all(tenants.iter().enumerate().map(|(n, tenant)| {
        let (app, host) = (app.clone(), format!("host-{n}"));
        async move { register(&app, tenant, "worker-0", &host).await }
    }))
    .await;
    for (n, (status, body)) in answers.iter().enumerate() {
        assert_eq!(*status, StatusCode::CREATED, "{n}: {body}");
    }
    for (n, tenant) in tenants.iter().enumerate() {
        let (host, ..) = worker(&app, tenant, "worker-0").await;
        assert_eq!(host, format!("host-{n}"));
    }
}

/// While servers are replaced one by one, 0.1.133 goes on registering workers on
/// the new structure, and each version finds the workers of the other.
#[tokio::test]
async fn the_version_before_registers_beside_this_one() {
    // The statement of 0.1.133.
    const OLD_UPSERT: &str = "INSERT INTO workers ( \
            id, organization_id, queue_name, queue_names, hostname, worker_type, \
            max_concurrent_jobs, current_job_count, status, last_heartbeat, \
            metadata, version, created_at, updated_at) \
         VALUES ($1, $2, 'q', ARRAY['q'], $3, NULL, 5, 0, 'healthy', NOW(), '{}', NULL, NOW(), NOW()) \
         ON CONFLICT (id) DO UPDATE SET status = 'healthy', last_heartbeat = NOW(), \
            hostname = EXCLUDED.hostname, updated_at = NOW() \
         WHERE workers.organization_id = EXCLUDED.organization_id";
    let db = TestDatabase::new().await;
    let app = app(&db);
    let first = seed_tenant(db.pool(), "starter").await;
    let second = seed_tenant(db.pool(), "starter").await;
    let old_register = |tenant: &Tenant, host: &str| {
        sqlx::query(OLD_UPSERT)
            .bind("worker-1")
            .bind(tenant.org_id.clone())
            .bind(host.to_string())
            .execute(db.pool())
    };
    old_register(&first, "old").await.expect("0.1.133");
    assert_eq!(worker(&app, &first, "worker-1").await.0, "old");
    let (status, body) = register(&app, &first, "worker-1", "new").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = register(&app, &second, "worker-1", "other").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // 0.1.133 takes the first one back, and still refuses the second one.
    let back = old_register(&first, "old again").await.expect("0.1.133");
    assert_eq!(back.rows_affected(), 1);
    assert_eq!(worker(&app, &first, "worker-1").await.0, "old again");
    let refused = old_register(&second, "old").await.expect("0.1.133");
    assert_eq!(refused.rows_affected(), 0);
    assert_eq!(worker(&app, &second, "worker-1").await.0, "other");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workers")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 2);
}
