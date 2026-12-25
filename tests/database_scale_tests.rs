#![cfg(feature = "docker-tests")]
//! What the database does on large tables: deletions that outlive a request,
//! claims beside a hundred thousand delayed jobs, sweeps in batches, retention
//! that reads what is due, and servers that start together.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sqlx::migrate::Migrate;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{ConnectOptions, Connection, PgPool, Row};
use tokio::sync::watch;
use tower::ServiceExt;

use spooled_backend::api::{router, AppState};
use spooled_backend::config::{DatabaseSettings, QueueSettings, Settings, WorkerSettings};
use spooled_backend::db::Database;
use spooled_backend::grpc::proto::queue_service_server::QueueService;
use spooled_backend::grpc::proto::{DequeueRequest, EnqueueRequest};
use spooled_backend::grpc::services::QueueServiceImpl;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;
use spooled_backend::scheduler::Scheduler;

use common::TestDatabase;

const ADMIN: &str = "database-scale-admin";

struct Tenant {
    org: String,
    key: String,
}

async fn tenant(pool: &PgPool, plan: &str) -> Tenant {
    let org = uuid::Uuid::new_v4().to_string();
    let slug = format!("scale-{}", &org[..8]);
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, custom_limits) \
         VALUES ($1, $2, $2, $3, '{\"rate_limit_requests_per_second\": 100000, \"rate_limit_burst\": 100000}')",
    )
    .bind(&org)
    .bind(&slug)
    .bind(plan)
    .execute(pool)
    .await
    .expect("seed org");
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues) \
         VALUES ($1, $2, $3, $4, $5, 'scale', '{*}')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&org)
    .bind(bcrypt::hash(&key, 4).expect("hash key"))
    .bind(key.chars().take(8).collect::<String>())
    .bind(spooled_backend::models::api_key_lookup_hash(&key))
    .execute(pool)
    .await
    .expect("seed key");
    Tenant { org, key }
}

fn app(pool: &Arc<PgPool>) -> Router {
    let mut settings = Settings::load_for_testing();
    settings.registration.admin_api_key = Some(ADMIN.to_string());
    router(AppState::new(
        Database::from_pool(Arc::clone(pool)),
        None,
        Metrics::new(),
        settings,
    ))
}

fn scheduler_with(pool: &Arc<PgPool>, metrics: &Arc<Metrics>) -> Scheduler {
    Scheduler::new(
        Arc::clone(pool),
        None,
        Arc::clone(metrics),
        Arc::new(OutgoingWebhookService::new((**pool).clone(), 1, 4)),
    )
}

/// A scheduler as the server runs it, until `stop` is sent.
fn running_scheduler(pool: &Arc<PgPool>) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let (stop, stopped) = watch::channel(false);
    let scheduler = scheduler_with(pool, &Arc::new(Metrics::new()));
    let task = tokio::spawn(async move { scheduler.run(stopped).await.expect("scheduler") });
    (stop, task)
}

/// A pool of its own for a server that is stopped, or needs more connections.
async fn own_pool(db: &TestDatabase, connections: u32) -> Arc<PgPool> {
    Arc::new(
        PgPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(Duration::from_secs(60))
            .connect_with((*db.pool.connect_options()).clone())
            .await
            .expect("own pool"),
    )
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    req = if key == ADMIN {
        req.header("X-Admin-Key", ADMIN)
    } else {
        req.header("Authorization", format!("Bearer {key}"))
    };
    if body.is_some() {
        req = req.header("Content-Type", "application/json");
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let res = app
        .clone()
        .oneshot(req.body(body).unwrap())
        .await
        .expect("request");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `n` jobs in one statement, a millisecond apart, the last one a minute old.
async fn seed_jobs(pool: &PgPool, org: &str, queue: &str, status: &str, n: i32) {
    sqlx::query(
        "INSERT INTO jobs (organization_id, queue_name, status, payload, created_at, updated_at, completed_at) \
         SELECT $1, $2, $3, '{}', t, t, CASE WHEN $3 = 'completed' THEN t END \
         FROM (SELECT NOW() - INTERVAL '1 minute' - g * INTERVAL '1 millisecond' AS t \
               FROM generate_series(1, $4) g) x",
    )
    .bind(org)
    .bind(queue)
    .bind(status)
    .bind(n)
    .execute(pool)
    .await
    .expect("seed jobs");
}

async fn count(pool: &PgPool, sql: &'static str, id: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect(sql)
}

async fn jobs_in(pool: &PgPool, org: &str, queue: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE organization_id = $1 AND queue_name = $2")
        .bind(org)
        .bind(queue)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Wait up to `secs` for a query to say `true`.
async fn wait_until(pool: &PgPool, secs: u64, what: &str, sql: &'static str, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let done: bool = sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(pool)
            .await
            .expect(sql);
        if done {
            return;
        }
        assert!(Instant::now() < deadline, "after {secs} s: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

// ---- deletions ----

/// Deleting a job takes `ms` milliseconds, as it does by the hundred thousand
/// on a busy host.
async fn slow_deletes(pool: &PgPool, ms: i32) {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS slow_deletes (ms INTEGER); \
         TRUNCATE slow_deletes; \
         CREATE OR REPLACE FUNCTION slow_delete() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_sleep(ms / 1000.0) FROM slow_deletes WHERE ms > 0; RETURN OLD; END $$; \
         CREATE OR REPLACE TRIGGER slow_delete BEFORE DELETE ON jobs \
         FOR EACH ROW EXECUTE FUNCTION slow_delete()",
    )
    .execute(pool)
    .await
    .unwrap();
    set_delete_time(pool, ms).await;
}

async fn set_delete_time(pool: &PgPool, ms: i32) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DELETE FROM slow_deletes; INSERT INTO slow_deletes VALUES ({ms})"
    )))
    .execute(pool)
    .await
    .unwrap();
}

/// Six thousand jobs at this time each need more than the 30 seconds a request has.
const LARGE: i32 = 6_000;
const SLOW_MS: i32 = 6;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_queue_is_deleted_behind_the_answer_and_nothing_else_is() {
    let db = TestDatabase::new().await;
    let pool = own_pool(&db, 8).await;
    let (a, b) = (
        tenant(&pool, "enterprise").await,
        tenant(&pool, "enterprise").await,
    );
    let app = app(&pool);
    seed_jobs(&pool, &a.org, "big", "pending", LARGE).await;
    seed_jobs(&pool, &a.org, "other", "pending", 3).await;
    seed_jobs(&pool, &b.org, "big", "pending", 2).await;
    sqlx::query(
        "INSERT INTO dead_letter_queue (job_id, organization_id, queue_name, reason, original_payload) \
         SELECT id, organization_id, queue_name, 'x', '{}' FROM jobs WHERE queue_name = 'big'",
    )
    .execute(&*pool)
    .await
    .unwrap();
    slow_deletes(&pool, SLOW_MS).await;

    let started = Instant::now();
    let delete = "/api/v1/queues/big?delete_jobs=true";
    let (status, body) = call(&app, "DELETE", delete, &a.key, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "deleting", "{body}");
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "{:?}",
        started.elapsed()
    );

    // Meanwhile the queue says what happens to it, no worker gets a job of it,
    // and what is enqueued now was not asked to go.
    let (_, queue) = call(&app, "GET", "/api/v1/queues/big", &a.key, None).await;
    assert_eq!(queue["enabled"], false, "{queue}");
    assert_eq!(
        queue["settings"]["paused_reason"],
        "The queue is being deleted"
    );
    let claim = json!({"queue_name": "big", "worker_id": "w", "limit": 5});
    let (status, claimed) = call(
        &app,
        "POST",
        "/api/v1/jobs/claim",
        &a.key,
        Some(claim.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    assert_eq!(claimed["jobs"], json!([]));
    let new = json!({"queue_name": "big", "payload": {"new": true}});
    let (status, new) = call(&app, "POST", "/api/v1/jobs", &a.key, Some(new)).await;
    assert_eq!(status, StatusCode::CREATED, "{new}");

    // Batches are committed one by one.
    wait_until(
        &pool,
        60,
        "no batch was committed",
        "SELECT COUNT(*) BETWEEN 2 AND 6000 FROM jobs WHERE organization_id = $1 AND queue_name = 'big'",
        &a.org,
    )
    .await;
    set_delete_time(&pool, 0).await;
    wait_until(
        &pool,
        60,
        "the deletion did not finish",
        "SELECT NOT EXISTS (SELECT 1 FROM pending_deletions WHERE organization_id = $1)",
        &a.org,
    )
    .await;

    assert_eq!(
        jobs_in(&pool, &a.org, "big").await,
        1,
        "only the new job is left"
    );
    assert_eq!(jobs_in(&pool, &a.org, "other").await, 3);
    assert_eq!(jobs_in(&pool, &b.org, "big").await, 2);
    let copies = "SELECT COUNT(*) FROM dead_letter_queue WHERE organization_id = $1";
    assert_eq!(count(&pool, copies, &a.org).await, 0);
    assert_eq!(count(&pool, copies, &b.org).await, 2);
    let configs = "SELECT COUNT(*) FROM queue_config WHERE organization_id = $1";
    assert_eq!(count(&pool, configs, &a.org).await, 0);
    let (_, claimed) = call(&app, "POST", "/api/v1/jobs/claim", &a.key, Some(claim)).await;
    assert_eq!(claimed["jobs"][0]["id"], new["id"], "{claimed}");

    // A small rest goes in one transaction, as before.
    let (status, _) = call(&app, "DELETE", delete, &a.key, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&app, "DELETE", delete, &a.key, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_survives_the_server_that_started_it() {
    let db = TestDatabase::new().await;
    let a = tenant(db.pool(), "enterprise").await;
    seed_jobs(db.pool(), &a.org, "big", "pending", LARGE).await;
    slow_deletes(db.pool(), SLOW_MS).await;

    // A server of its own: it answers, and its process ends.
    let options = (*db.pool.connect_options()).clone();
    let key = a.key.clone();
    let status = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let status = runtime.block_on(async move {
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect_with(options)
                .await
                .unwrap();
            let app = app(&Arc::new(pool));
            let delete = "/api/v1/queues/big?delete_jobs=true";
            call(&app, "DELETE", delete, &key, None).await.0
        });
        runtime.shutdown_background();
        status
    })
    .join()
    .unwrap();
    assert_eq!(status, StatusCode::ACCEPTED);

    // The queue gets a new configuration while its old jobs still wait.
    let pool = own_pool(&db, 8).await;
    let app = app(&pool);
    let config = json!({"max_retries": 7});
    let (status, body) = call(
        &app,
        "PUT",
        "/api/v1/queues/big/config",
        &a.key,
        Some(config),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    set_delete_time(&pool, 0).await;
    let left = jobs_in(&pool, &a.org, "big").await;
    assert!(left > 0, "the deletion went on without its server");
    sqlx::query("UPDATE pending_deletions SET worked_at = NOW() - INTERVAL '2 minutes'")
        .execute(&*pool)
        .await
        .unwrap();
    let (stop, scheduler) = running_scheduler(&pool);
    wait_until(
        &pool,
        60,
        "the next server did not carry on",
        "SELECT NOT EXISTS (SELECT 1 FROM pending_deletions WHERE organization_id = $1)",
        &a.org,
    )
    .await;
    stop.send(true).unwrap();
    scheduler.await.unwrap();

    assert_eq!(jobs_in(&pool, &a.org, "big").await, 0);
    let (_, queue) = call(&app, "GET", "/api/v1/queues/big", &a.key, None).await;
    assert_eq!(
        queue["max_retries"], 7,
        "the new configuration stays: {queue}"
    );
    assert_eq!(queue["enabled"], true, "and is not left paused: {queue}");
    assert_eq!(queue["settings"]["paused_reason"], Value::Null, "{queue}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_organization_is_gone_at_once_and_its_rows_soon_after() {
    let db = TestDatabase::new().await;
    let pool = own_pool(&db, 10).await;
    let app = app(&pool);
    let (own, by_admin, other) = (
        tenant(&pool, "enterprise").await,
        tenant(&pool, "enterprise").await,
        tenant(&pool, "enterprise").await,
    );
    for t in [&own, &by_admin, &other] {
        let n = if t.org == other.org { 5 } else { LARGE };
        seed_jobs(&pool, &t.org, "done", "completed", n).await;
        for sql in [
            "INSERT INTO workflows (organization_id, name, status) VALUES ($1, 'w', 'completed')",
            "INSERT INTO webhook_deliveries (organization_id, provider, event_type, payload) \
             VALUES ($1, 'custom', 'e', '{}')",
            "INSERT INTO dead_letter_queue (job_id, organization_id, queue_name, reason, original_payload) \
             VALUES ('gone', $1, 'q', 'x', '{}')",
            "INSERT INTO schedules (id, organization_id, name, cron_expression, queue_name, payload_template, is_active) \
             VALUES ('s-' || $1, $1, 's', '0 0 * * *', 'q', '{}', FALSE)",
            "INSERT INTO schedule_runs (schedule_id, status) VALUES ('s-' || $1, 'completed')",
            "INSERT INTO outgoing_webhooks (id, organization_id, name, url, events) \
             VALUES ('h-' || $1, $1, 'h', 'https://example.com', '{job.completed}')",
            "INSERT INTO outgoing_webhook_deliveries (webhook_id, event, payload, status) \
             VALUES ('h-' || $1, 'job.completed', '{}', 'success')",
            "INSERT INTO queue_config (organization_id, queue_name) VALUES ($1, 'q')",
        ] {
            sqlx::query(sql).bind(&t.org).execute(&*pool).await.expect(sql);
        }
    }
    slow_deletes(&pool, SLOW_MS).await;

    let own_uri = format!("/api/v1/organizations/{}", own.org);
    let admin_uri = format!(
        "/api/v1/admin/organizations/{}?hard_delete=true",
        by_admin.org
    );
    let ((first, body), (second, _)) = tokio::join!(
        call(&app, "DELETE", &own_uri, &own.key, None),
        call(&app, "DELETE", &admin_uri, ADMIN, None),
    );
    assert_eq!(
        (first, second),
        (StatusCode::ACCEPTED, StatusCode::ACCEPTED),
        "{body}"
    );
    for t in [&own, &by_admin] {
        let (status, _) = call(&app, "GET", "/api/v1/jobs", &t.key, None).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "the key is refused at once"
        );
        let uri = format!("/api/v1/admin/organizations/{}", t.org);
        let (status, seen) = call(&app, "GET", &uri, ADMIN, None).await;
        assert_eq!(
            (status, &seen["plan_tier"]),
            (StatusCode::OK, &json!("deleted"))
        );
    }

    set_delete_time(&pool, 0).await;
    for t in [&own, &by_admin] {
        wait_until(
            &pool,
            60,
            "the deletion did not finish",
            "SELECT NOT EXISTS (SELECT 1 FROM organizations WHERE id = $1)",
            &t.org,
        )
        .await;
        for table in [
            "SELECT COUNT(*) FROM jobs WHERE organization_id = $1",
            "SELECT COUNT(*) FROM workflows WHERE organization_id = $1",
            "SELECT COUNT(*) FROM webhook_deliveries WHERE organization_id = $1",
            "SELECT COUNT(*) FROM dead_letter_queue WHERE organization_id = $1",
            "SELECT COUNT(*) FROM api_keys WHERE organization_id = $1",
            "SELECT COUNT(*) FROM pending_deletions WHERE organization_id = $1",
        ] {
            assert_eq!(count(&pool, table, &t.org).await, 0, "{table}");
            if !table.contains("pending") {
                assert!(count(&pool, table, &other.org).await > 0, "{table}");
            }
        }
    }
    let (status, _) = call(&app, "GET", "/api/v1/jobs", &other.key, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&app, "DELETE", &admin_uri, ADMIN, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A small one is gone with the answer.
    let uri = format!("/api/v1/admin/organizations/{}?hard_delete=true", other.org);
    let (status, _) = call(&app, "DELETE", &uri, ADMIN, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let left = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1";
    assert_eq!(count(&pool, left, &other.org).await, 0);
}

// ---- the cost of the calls and sweeps that never stop ----

/// Rows and index entries the statements of `work` read, on connections of its own.
async fn rows_read<T, Fut>(db: &TestDatabase, work: impl FnOnce(Arc<PgPool>) -> Fut) -> (i64, T)
where
    Fut: std::future::Future<Output = T>,
{
    const READ: &str = "SELECT ( \
            SELECT COALESCE(SUM(seq_tup_read + COALESCE(idx_tup_fetch, 0)), 0) \
            FROM pg_stat_user_tables WHERE relname IN ('jobs', 'job_history') \
         )::BIGINT + ( \
            SELECT COALESCE(SUM(idx_tup_read), 0) \
            FROM pg_stat_user_indexes WHERE relname IN ('jobs', 'job_history') \
         )::BIGINT";
    // What the sessions of the test read while they filled the tables counts from the
    // moment they report it, up to ten seconds later. So they do it now.
    let mut sessions = Vec::new();
    while let Some(session) = db.pool().try_acquire() {
        sessions.push(session);
    }
    for session in &mut sessions {
        sqlx::raw_sql("SELECT pg_stat_force_next_flush()")
            .execute(&mut **session)
            .await
            .unwrap();
    }
    drop(sessions);
    let before: i64 = sqlx::query_scalar(READ).fetch_one(db.pool()).await.unwrap();
    let name = format!("measured-{}", uuid::Uuid::new_v4().simple());
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with((*db.pool.connect_options()).clone().application_name(&name))
        .await
        .unwrap();
    let result = work(Arc::new(pool.clone())).await;
    // A session reports what it read at the latest when it ends.
    pool.close().await;
    wait_until(
        db.pool(),
        60,
        "the measured sessions did not end",
        "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name = $1)",
        &name,
    )
    .await;
    let after: i64 = sqlx::query_scalar(READ).fetch_one(db.pool()).await.unwrap();
    (after - before, result)
}

async fn analyzed(pool: &PgPool) {
    for sql in ["VACUUM ANALYZE jobs", "VACUUM ANALYZE job_history"] {
        sqlx::raw_sql(sql).execute(pool).await.unwrap();
    }
}

fn grpc_on(pool: &Arc<PgPool>) -> QueueServiceImpl {
    QueueServiceImpl::new(
        Arc::clone(pool),
        Arc::new(Metrics::new()),
        None,
        Arc::new(OutgoingWebhookService::new((**pool).clone(), 1, 4)),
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

const WAITING: i32 = 20_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_reads_only_jobs_a_worker_can_take() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise").await;
    // Older than anything that is ready, so they come first in claim order.
    seed_jobs(db.pool(), &t.org, "q", "scheduled", WAITING).await;
    seed_jobs(db.pool(), &t.org, "q", "pending", 5_000).await;
    sqlx::raw_sql(
        "UPDATE jobs SET scheduled_at = NOW() + INTERVAL '1 day' WHERE status = 'scheduled'; \
         UPDATE jobs SET dependencies_met = FALSE WHERE status = 'pending'",
    )
    .execute(db.pool())
    .await
    .unwrap();
    analyzed(db.pool()).await;

    let claim = json!({"queue_name": "q", "worker_id": "w", "limit": 10});
    let (read, (rest, unary)) = rows_read(&db, |pool| {
        let (key, claim) = (t.key.clone(), claim.clone());
        async move {
            let rest = call(&app(&pool), "POST", "/api/v1/jobs/claim", &key, Some(claim)).await;
            let dequeue = DequeueRequest {
                queue_name: "q".into(),
                worker_id: "w".into(),
                lease_duration_secs: 60,
                batch_size: 1,
            };
            let unary = grpc_on(&pool).dequeue(grpc(&key, dequeue)).await;
            (rest, unary.expect("gRPC Dequeue").into_inner())
        }
    })
    .await;
    assert_eq!((rest.0, &rest.1["jobs"]), (StatusCode::OK, &json!([])));
    assert!(unary.jobs.is_empty());
    assert!(
        read < 1_000,
        "two empty polls read {read} rows of {}",
        WAITING + 5_000
    );

    // A delayed job whose time has come is claimed without the scheduler, after
    // the ones that are ready, and the answer keeps the order of the queue.
    let app = app(&db.pool);
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload, priority, scheduled_at) VALUES \
         ('due', $1, 'q', 'scheduled', '{}', 0, NOW() - INTERVAL '1 second'), \
         ('low', $1, 'q', 'pending', '{}', -5, NULL), ('high', $1, 'q', 'pending', '{}', 5, NULL)",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    let (_, claimed) = call(&app, "POST", "/api/v1/jobs/claim", &t.key, Some(claim)).await;
    let ids: Vec<_> = claimed["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|j| j["id"].clone())
        .collect();
    assert_eq!(ids, ["high", "due", "low"], "{claimed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enqueue_costs_the_same_behind_any_backlog() {
    let db = TestDatabase::new().await;
    let unlimited = tenant(db.pool(), "enterprise").await;
    let outgrown = tenant(db.pool(), "pro").await;
    sqlx::query("UPDATE organizations SET custom_limits = custom_limits || '{\"max_active_jobs\": 100}' WHERE id = $1")
        .bind(&outgrown.org)
        .execute(db.pool())
        .await
        .unwrap();
    for t in [&unlimited, &outgrown] {
        seed_jobs(db.pool(), &t.org, "q", "pending", WAITING).await;
        seed_jobs(db.pool(), &t.org, "q", "completed", WAITING).await;
    }
    analyzed(db.pool()).await;

    for (t, expected) in [
        (&unlimited, StatusCode::CREATED),
        (&outgrown, StatusCode::TOO_MANY_REQUESTS),
    ] {
        let (read, (status, body)) = rows_read(&db, |pool| {
            let key = t.key.clone();
            async move {
                let job = json!({"queue_name": "q", "payload": {}});
                call(&app(&pool), "POST", "/api/v1/jobs", &key, Some(job)).await
            }
        })
        .await;
        assert_eq!(status, expected, "{body}");
        assert!(read < 3_000, "an enqueue read {read} rows: {body}");
        if expected == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(
                (&body["resource"], &body["limit"]),
                (&json!("active_jobs"), &json!(100))
            );
        }
    }
}

/// Whatever holds the lock of the active-jobs limit, the requests that wait for
/// it give their connections back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_enqueue_does_not_wait_long_for_the_active_jobs_lock() {
    let db = TestDatabase::new().await;
    let pool = own_pool(&db, 10).await;
    let t = tenant(&pool, "pro").await;
    let app = app(&pool);
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('res_limit:' || $1 || ':active_jobs'))")
        .bind(&t.org)
        .execute(&mut *holder)
        .await
        .unwrap();

    let started = Instant::now();
    let job = json!({"queue_name": "q", "payload": {}});
    let bulk = json!({"queue_name": "q", "jobs": [{"payload": {}}, {"payload": {}}]});
    let service = grpc_on(&pool);
    let enqueue = EnqueueRequest {
        queue_name: "q".into(),
        payload: Some(Default::default()),
        ..Default::default()
    };
    let answers = async {
        tokio::join!(
            call(&app, "POST", "/api/v1/jobs", &t.key, Some(job.clone())),
            call(&app, "POST", "/api/v1/jobs/bulk", &t.key, Some(bulk)),
            service.enqueue(grpc(&t.key, enqueue)),
        )
    };
    let (one, many, unary) = tokio::time::timeout(Duration::from_secs(25), answers)
        .await
        .expect("the enqueues wait for the lock without end");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    for (status, body) in [one, many] {
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["code"], "RATE_LIMIT_EXCEEDED", "{body}");
        assert_eq!(body["details"]["retry_after_seconds"], 1, "{body}");
    }
    assert_eq!(unary.unwrap_err().code(), tonic::Code::ResourceExhausted);
    assert_eq!(jobs_in(&pool, &t.org, "q").await, 0);
    let today = "SELECT COALESCE(get_daily_jobs($1), 0)";
    assert_eq!(
        count(&pool, today, &t.org).await,
        0,
        "the daily quota is given back"
    );

    holder.rollback().await.unwrap();
    let (status, body) = call(&app, "POST", "/api/v1/jobs", &t.key, Some(job)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// Every retry is a transaction that may lose a deadlock; it runs again then.
#[tokio::test]
async fn a_retry_survives_being_the_deadlock_victim() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise").await;
    let app = app(&db.pool);
    sqlx::query(
        "INSERT INTO workflows (id, organization_id, name, status, total_jobs, failed_jobs, completed_at) \
         VALUES ('flow', $1, 'flow', 'failed', 1, 1, NOW())",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload, workflow_id) VALUES \
         ('one', $1, 'q', 'deadletter', '{}', NULL), ('two', $1, 'q', 'deadletter', '{}', NULL), \
         ('step', $1, 'q', 'deadletter', '{}', 'flow')",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    // A sequence keeps its value when the transaction rolls back.
    sqlx::raw_sql(
        "CREATE SEQUENCE conflicts; \
         CREATE FUNCTION conflict_once() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN \
         IF nextval('conflicts') % 2 = 1 THEN RAISE EXCEPTION 'deadlock detected' USING ERRCODE = '40P01'; END IF; \
         RETURN NEW; END $$; \
         CREATE TRIGGER conflict_once BEFORE UPDATE OF status ON jobs \
         FOR EACH ROW WHEN (NEW.status = 'pending') EXECUTE FUNCTION conflict_once()",
    )
    .execute(db.pool())
    .await
    .unwrap();
    for (uri, body) in [
        ("/api/v1/jobs/one/retry", None),
        ("/api/v1/jobs/dlq/retry", Some(json!({"job_ids": ["two"]}))),
        ("/api/v1/workflows/flow/retry", None),
    ] {
        let (status, answer) = call(&app, "POST", uri, &t.key, body).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {answer}");
    }
    let waiting = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1 AND status = 'pending'";
    assert_eq!(count(db.pool(), waiting, &t.org).await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_due_jobs_are_activated_in_batches() {
    let db = TestDatabase::new().await;
    let pool = own_pool(&db, 5).await;
    let t = tenant(&pool, "enterprise").await;
    let many = 2_500;
    seed_jobs(&pool, &t.org, "due", "scheduled", many).await;
    sqlx::raw_sql(
        "UPDATE jobs SET scheduled_at = NOW() - INTERVAL '1 second'; \
         CREATE FUNCTION slow_update() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_sleep(0.002); RETURN NEW; END $$; \
         CREATE TRIGGER slow_update BEFORE UPDATE ON jobs FOR EACH ROW EXECUTE FUNCTION slow_update()",
    )
    .execute(&*pool)
    .await
    .unwrap();
    let (stop, scheduler) = running_scheduler(&pool);
    let activated = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1 AND status = 'pending'";
    wait_until(
        &pool,
        60,
        "nothing was activated",
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE organization_id = $1 AND status = 'pending')",
        &t.org,
    )
    .await;
    let first = count(&pool, activated, &t.org).await;
    assert!(
        first < i64::from(many),
        "all {first} jobs in one transaction"
    );
    wait_until(
        &pool,
        60,
        "not all were activated",
        "SELECT NOT EXISTS (SELECT 1 FROM jobs WHERE organization_id = $1 AND status = 'scheduled')",
        &t.org,
    )
    .await;
    stop.send(true).unwrap();
    scheduler.await.unwrap();

    // Lost leases go the same way, and one pass takes more than one batch.
    sqlx::raw_sql(
        "DROP TRIGGER slow_update ON jobs; \
         UPDATE jobs SET status = 'processing', assigned_worker_id = 'w', lease_id = 'l', \
                         lease_expires_at = NOW() - INTERVAL '1 second', \
                         retry_count = CASE WHEN created_at < NOW() - INTERVAL '61 seconds' THEN max_retries ELSE 0 END",
    )
    .execute(&*pool)
    .await
    .unwrap();
    let exhausted =
        "SELECT COUNT(*) FROM jobs WHERE organization_id = $1 AND retry_count >= max_retries";
    let exhausted = count(&pool, exhausted, &t.org).await;
    assert!(exhausted > 1_000);
    let scheduler = scheduler_with(&pool, &Arc::new(Metrics::new()));
    scheduler.recover_expired_leases().await.unwrap();
    let dead = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1 AND status = 'deadletter'";
    assert_eq!(count(&pool, dead, &t.org).await, exhausted);
    assert_eq!(
        count(&pool, activated, &t.org).await,
        i64::from(many) - exhausted
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retention_reads_what_is_due_and_deletes_it() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise").await;
    let free = tenant(db.pool(), "free").await;
    seed_jobs(db.pool(), &t.org, "q", "completed", WAITING).await;
    sqlx::raw_sql(
        "INSERT INTO job_history (job_id, event_type, details, created_at) \
         SELECT id, e, '{}', created_at FROM jobs, UNNEST(ARRAY['created', 'completed']) e",
    )
    .execute(db.pool())
    .await
    .unwrap();
    analyzed(db.pool()).await;
    let scheduler_pass = |pool: Arc<PgPool>| async move {
        let scheduler = scheduler_with(&pool, &Arc::new(Metrics::new()));
        scheduler.cleanup_stale_workers().await.unwrap();
    };
    let (read, ()) = rows_read(&db, scheduler_pass).await;
    assert!(
        read < 2_000,
        "a pass with nothing to delete read {read} rows"
    );

    // The free plan keeps jobs for 3 days and history for 1, enterprise 90.
    for t in [&t, &free] {
        sqlx::query(
            "INSERT INTO jobs (id, organization_id, queue_name, status, payload, created_at, updated_at, completed_at) \
             SELECT k || days || $1, $1, 'old', k, '{}', at, at, CASE WHEN k <> 'deadletter' THEN at END \
             FROM UNNEST(ARRAY['completed', 'cancelled', 'deadletter']) k, UNNEST(ARRAY[2, 4]) days, \
                  LATERAL (SELECT NOW() - make_interval(days => days)) x(at)",
        )
        .bind(&t.org)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO job_history (job_id, event_type, details, created_at) \
             SELECT id, 'created', '{}', created_at FROM jobs WHERE organization_id = $1 AND queue_name = 'old'",
        )
        .bind(&t.org)
        .execute(db.pool())
        .await
        .unwrap();
    }
    scheduler_pass(Arc::clone(&db.pool)).await;
    let history = "SELECT COUNT(*) FROM job_history h JOIN jobs j ON j.id = h.job_id \
                   WHERE j.organization_id = $1 AND j.queue_name = 'old'";
    assert_eq!(jobs_in(db.pool(), &t.org, "old").await, 6);
    assert_eq!(count(db.pool(), history, &t.org).await, 6);
    assert_eq!(
        jobs_in(db.pool(), &free.org, "old").await,
        3,
        "the ones of 2 days stay"
    );
    assert_eq!(count(db.pool(), history, &free.org).await, 0);
}

#[tokio::test]
async fn retention_goes_on_when_the_sweep_before_it_fails() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "free").await;
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload, retry_count, expires_at, created_at, updated_at, completed_at) VALUES \
         ('expired', $1, 'q', 'pending', '{}', 1, NOW() - INTERVAL '1 hour', NOW() - INTERVAL '2 hours', NOW(), NULL), \
         ('old', $1, 'q', 'completed', '{}', 0, NULL, NOW() - INTERVAL '9 days', NOW() - INTERVAL '9 days', NOW() - INTERVAL '9 days')",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::raw_sql(
        "CREATE FUNCTION refuse() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'refused'; END $$; \
         CREATE TRIGGER refuse BEFORE UPDATE OF status ON jobs FOR EACH ROW \
         WHEN (NEW.status = 'deadletter') EXECUTE FUNCTION refuse()",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let _ = scheduler_with(&db.pool, &Arc::new(Metrics::new()))
        .cleanup_stale_workers()
        .await;
    let left: Vec<String> = sqlx::query_scalar("SELECT id FROM jobs WHERE organization_id = $1")
        .bind(&t.org)
        .fetch_all(db.pool())
        .await
        .unwrap();
    assert_eq!(left, ["expired"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_dashboard_counts_once_and_shows_no_zeros_for_an_error() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise").await;
    seed_jobs(db.pool(), &t.org, "old", "completed", WAITING).await;
    sqlx::raw_sql(
        "UPDATE jobs SET created_at = NOW() - INTERVAL '3 days', updated_at = NOW() - INTERVAL '3 days', \
                         completed_at = NOW() - INTERVAL '3 days'",
    )
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO jobs (organization_id, queue_name, status, payload, created_at, started_at, completed_at, updated_at) \
         SELECT $1, q, s, '{}', NOW() - created, \
                CASE WHEN s = 'completed' THEN NOW() - created + INTERVAL '10 seconds' END, \
                CASE WHEN s = 'completed' THEN NOW() - created + INTERVAL '30 seconds' END, NOW() - created \
         FROM (VALUES ('a', 'pending', INTERVAL '1 minute'), ('a', 'pending', INTERVAL '2 hours'), \
                      ('a', 'processing', INTERVAL '1 minute'), ('b', 'scheduled', INTERVAL '1 minute'), \
                      ('b', 'completed', INTERVAL '2 minutes'), ('b', 'completed', INTERVAL '5 hours'), \
                      ('b', 'deadletter', INTERVAL '2 minutes'), ('b', 'deadletter', INTERVAL '3 hours'), \
                      ('b', 'deadletter', INTERVAL '40 hours')) v(q, s, created)",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    // A paused queue without jobs comes first, a configured one is not repeated.
    sqlx::query(
        "INSERT INTO queue_config (organization_id, queue_name, enabled) VALUES ($1, 'z', FALSE), ($1, 'b', TRUE)",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    analyzed(db.pool()).await;

    let dashboard = |pool: Arc<PgPool>| {
        let key = t.key.clone();
        async move { call(&app(&pool), "GET", "/api/v1/dashboard", &key, None).await }
    };
    let (read, (status, seen)) = rows_read(&db, dashboard).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    let jobs = json!({
        "total": WAITING + 9, "pending": 2, "scheduled": 1, "processing": 1, "completed_24h": 2,
        "failed_24h": 2, "deadletter": 3, "avg_wait_time_ms": 10000.0, "avg_processing_time_ms": 20000.0
    });
    assert_eq!(seen["jobs"], jobs);
    assert_eq!(
        seen["recent_activity"],
        json!({"jobs_created_1h": 5, "jobs_completed_1h": 1, "jobs_failed_1h": 1})
    );
    let queue = |name: &str, pending: i64, processing: i64, paused: bool| json!({"name": name, "pending": pending, "processing": processing, "paused": paused});
    assert_eq!(
        seen["queues"],
        json!([
            queue("z", 0, 0, true),
            queue("a", 2, 1, false),
            queue("b", 0, 0, false),
            queue("old", 0, 0, false)
        ])
    );
    assert!(
        // `total` counts them; each of the other numbers has a range of its own.
        read < i64::from(WAITING) * 5 / 2,
        "{read} rows for one dashboard of {WAITING} jobs"
    );
    let (_, queues) = call(&app(&db.pool), "GET", "/api/v1/queues", &t.key, None).await;
    let names: Vec<_> = queues
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["queue_name"].clone())
        .collect();
    assert_eq!(names, ["a", "b", "old", "z"]);

    sqlx::raw_sql("ALTER TABLE jobs RENAME COLUMN completed_at TO elsewhere")
        .execute(db.pool())
        .await
        .unwrap();
    let (status, body) = call(&app(&db.pool), "GET", "/api/v1/dashboard", &t.key, None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_queue_age_counts_only_jobs_that_could_run_and_returns_to_zero() {
    let db = TestDatabase::new().await;
    let pool = own_pool(&db, 5).await;
    let t = tenant(&pool, "enterprise").await;
    let app = app(&pool);
    let metrics = Arc::new(Metrics::new());
    // What the gauge says after the metrics pass of a scheduler that just started.
    let measured = || async {
        metrics.job_max_age_seconds.set(-1);
        let (stop, stopped) = watch::channel(false);
        let scheduler = scheduler_with(&pool, &metrics);
        let task = tokio::spawn(async move { scheduler.run(stopped).await.unwrap() });
        let deadline = Instant::now() + Duration::from_secs(30);
        while metrics.job_max_age_seconds.get() == -1 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop.send(true).unwrap();
        task.await.unwrap();
        metrics.job_max_age_seconds.get()
    };
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload, created_at, updated_at, scheduled_at, dependencies_met, parent_job_id, expires_at) VALUES \
         ('parent', $1, 'q', 'completed', '{}', NOW() - INTERVAL '2 hours', NOW(), NULL, TRUE, NULL, NULL), \
         ('tomorrow', $1, 'q', 'scheduled', '{}', NOW() - INTERVAL '2 hours', NOW(), NOW() + INTERVAL '1 day', TRUE, NULL, NULL), \
         ('blocked', $1, 'q', 'pending', '{}', NOW() - INTERVAL '2 hours', NOW(), NULL, FALSE, 'parent', NULL), \
         ('released', $1, 'q', 'pending', '{}', NOW() - INTERVAL '2 hours', NOW(), NULL, TRUE, 'parent', NULL), \
         ('just-due', $1, 'q', 'pending', '{}', NOW() - INTERVAL '2 hours', NOW(), NOW() - INTERVAL '2 seconds', TRUE, NULL, NULL), \
         ('paused', $1, 'held', 'pending', '{}', NOW() - INTERVAL '2 hours', NOW(), NULL, TRUE, NULL, NULL)",
    )
    .bind(&t.org)
    .execute(&*pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO queue_config (organization_id, queue_name, enabled) VALUES ($1, 'held', FALSE)")
        .bind(&t.org)
        .execute(&*pool)
        .await
        .unwrap();
    let age = measured().await;
    assert!(
        (0..60).contains(&age),
        "nothing is late, but the gauge says {age} s"
    );
    let (_, stats) = call(&app, "GET", "/api/v1/queues/q/stats", &t.key, None).await;
    assert!(
        stats["max_job_age_seconds"].as_i64().unwrap() < 60,
        "{stats}"
    );

    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload, created_at) \
         VALUES ('late', $1, 'q', 'pending', '{}', NOW() - INTERVAL '20 minutes')",
    )
    .bind(&t.org)
    .execute(&*pool)
    .await
    .unwrap();
    let age = measured().await;
    assert!((1_200..1_300).contains(&age), "{age}");

    sqlx::raw_sql("DELETE FROM jobs WHERE status = 'pending'")
        .execute(&*pool)
        .await
        .unwrap();
    assert_eq!(measured().await, 0, "an empty queue is not late");
}

#[tokio::test]
async fn an_interrupted_index_build_is_repaired() {
    let db = TestDatabase::new().await;
    let invalid =
        "SELECT COUNT(*) FROM pg_index WHERE NOT indisvalid AND indexrelid::regclass::text LIKE $1";
    sqlx::raw_sql(
        "UPDATE pg_index SET indisvalid = FALSE WHERE indexrelid::regclass::text IN \
         ('idx_jobs_ready', 'idx_jobs_due', 'idx_jobs_active', 'idx_jobs_finished', 'idx_jobs_dead')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    assert_eq!(count(db.pool(), invalid, "idx_jobs_%").await, 5);
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::raw_sql(include_str!(
        "../migrations/20261225100500_jobs_indexes_repair.sql"
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(count(db.pool(), invalid, "idx_jobs_%").await, 0);
}

// ---- start-up, connections, schema ----

/// An empty database next to the test's own, dropped by the caller.
async fn empty_database(db: &TestDatabase) -> (String, PgConnectOptions) {
    let name = format!("empty_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(db.pool())
        .await
        .unwrap();
    let options = (*db.pool.connect_options()).clone().database(&name);
    (name, options)
}

async fn drop_database(db: &TestDatabase, name: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(db.pool())
    .await
    .unwrap();
}

/// The start of one server as `main` does it, a pool and then the migrations,
/// in a process of its own as far as it can tell.
fn start_server(options: &PgConnectOptions) -> std::thread::JoinHandle<Result<(), String>> {
    let options = options.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let pool = PgPoolOptions::new()
                .max_connections(3)
                .acquire_timeout(Duration::from_secs(60))
                .connect_with(options)
                .await
                .map_err(|e| e.to_string())?;
            let started = Database::from_pool(Arc::new(pool.clone()))
                .run_migrations()
                .await;
            pool.close().await;
            started.map_err(|e| format!("{e:#}"))
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn servers_that_start_together_all_come_up() {
    let db = TestDatabase::new().await;
    let (name, options) = empty_database(&db).await;
    let servers: Vec<_> = (0..3).map(|_| start_server(&options)).collect();
    let started: Vec<_> =
        tokio::task::spawn_blocking(|| servers.into_iter().map(|s| s.join().unwrap()).collect())
            .await
            .unwrap();
    assert_eq!(started, [Ok(()), Ok(()), Ok(())]);
    let mut older = sqlx::PgConnection::connect_with(&options).await.unwrap();
    let invalid: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pg_index WHERE NOT indisvalid")
        .fetch_one(&mut older)
        .await
        .unwrap();
    assert_eq!(invalid, 0);

    // A server of an older version, which holds the lock of the migrator itself.
    older.lock().await.unwrap();
    let waiting = start_server(&options);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !waiting.is_finished(),
        "it did not wait for the older server"
    );
    // An index build waits for the end of every transaction that has a snapshot when
    // it looks. One that stays open for the whole wait is caught by it sooner or later.
    let long: Vec<String> = sqlx::query_scalar(
        "SELECT query FROM pg_stat_activity WHERE datname = current_database() \
         AND pid <> pg_backend_pid() AND xact_start < NOW() - INTERVAL '2 seconds'",
    )
    .fetch_all(&mut older)
    .await
    .unwrap();
    assert_eq!(long, Vec::<String>::new(), "it waits in one transaction");
    older.unlock().await.unwrap();
    let waited = tokio::task::spawn_blocking(|| waiting.join().unwrap()).await;
    assert_eq!(waited.unwrap(), Ok(()));
    let held: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
         WHERE l.locktype = 'advisory' AND d.datname = current_database()",
    )
    .fetch_one(&mut older)
    .await
    .unwrap();
    assert_eq!(held, 0, "a migration lock was left behind");
    older.close().await.unwrap();
    drop_database(&db, &name).await;
}

/// 0.1.134 asks for the lock again and again in one transaction. Whether an index
/// build meets one of the asks is chance; here the snapshot of the ask stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_server_of_the_version_before_does_not_hold_up_the_migrations() {
    let db = TestDatabase::new().await;
    let (name, options) = empty_database(&db).await;
    let mut before = sqlx::PgConnection::connect_with(&options).await.unwrap();
    let server = start_server(&options);
    let held = "SELECT (l.classid::BIGINT << 32) | l.objid::BIGINT \
                FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
                WHERE l.locktype = 'advisory' AND d.datname = current_database()";
    let mut key: Option<i64> = None;
    while key.is_none() && !server.is_finished() {
        key = sqlx::query_scalar(held)
            .fetch_optional(&mut before)
            .await
            .unwrap();
    }
    let ask = format!(
        "SELECT pg_try_advisory_xact_lock({})",
        key.expect("the server holds the lock while it migrates")
    );
    sqlx::raw_sql("BEGIN ISOLATION LEVEL REPEATABLE READ")
        .execute(&mut before)
        .await
        .unwrap();
    let row = sqlx::raw_sql(sqlx::AssertSqlSafe(ask))
        .fetch_one(&mut before)
        .await
        .unwrap();
    assert!(!row.get::<bool, _>(0), "the migrations were already done");

    for _ in 0..600 {
        if server.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        server.is_finished(),
        "the migrations wait for the older one"
    );
    assert_eq!(server.join().unwrap(), Ok(()));
    let ended = sqlx::raw_sql("SELECT 1").execute(&mut before).await;
    assert!(ended.is_err(), "the older server was not sent away");
    drop_database(&db, &name).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_database_costs_no_request() {
    let db = TestDatabase::new().await;
    let database = Database::connect(&DatabaseSettings {
        url: db.pool.connect_options().to_url_lossy().to_string(),
        direct_url: None,
        max_connections: 5,
        min_connections: 5,
        acquire_timeout_secs: 30,
        list_statement_timeout_ms: 5_000,
    })
    .await
    .unwrap();
    let pool = database.pool();
    let mut all = Vec::new();
    for _ in 0..5 {
        all.push(pool.acquire().await.unwrap());
    }
    let mut sessions: Vec<i32> = Vec::new();
    for connection in &mut all {
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()");
        sessions.push(pid.fetch_one(&mut **connection).await.unwrap());
    }
    drop(all);

    let closed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FILTER (WHERE pg_terminate_backend(pid)) FROM UNNEST($1::INT[]) pid",
    )
    .bind(&sessions)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(closed, 5);
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    for n in 0..10 {
        let answer: Result<i32, _> = sqlx::query_scalar("SELECT 1").fetch_one(pool).await;
        assert!(answer.is_ok(), "request {n} after the restart: {answer:?}");
    }
}

/// Rows that tie on the sort column keep one order over all pages, whatever
/// happens to them in between.
#[tokio::test]
async fn pages_neither_repeat_nor_skip_rows_that_tie() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise").await;
    let app = app(&db.pool);
    sqlx::query(
        "INSERT INTO workflows (id, organization_id, name, status, created_at) \
         SELECT 'wf-' || MD5(g::TEXT), $1, 'w', 'running', '2026-01-01' FROM generate_series(1, 60) g",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::raw_sql(
        "INSERT INTO organizations (id, name, slug, plan_tier) \
         SELECT 'org-' || MD5(g::TEXT), 'tie', 'tie-' || g, 'starter' FROM generate_series(1, 60) g",
    )
    .execute(db.pool())
    .await
    .unwrap();
    for (uri, key, list) in [
        ("/api/v1/workflows?limit=20", t.key.as_str(), None),
        ("/api/v1/workflows?limit=20&status=running", t.key.as_str(), None),
        (
            "/api/v1/admin/organizations?limit=20&search=tie&sort_by=name",
            ADMIN,
            Some("organizations"),
        ),
        (
            "/api/v1/admin/organizations?limit=20&plan_tier=starter&sort_by=plan_tier&sort_order=desc",
            ADMIN,
            Some("organizations"),
        ),
    ] {
        let mut seen = std::collections::BTreeSet::new();
        for offset in [0, 20, 40] {
            let (status, page) = call(&app, "GET", &format!("{uri}&offset={offset}"), key, None).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            let rows = list.map_or(&page, |name| &page[name]).as_array().unwrap().clone();
            assert_eq!(rows.len(), 20, "{uri}");
            let ids: Vec<String> = rows.iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
            // A change moves a row to another place in the table.
            for sql in [
                "UPDATE workflows SET metadata = '{}' WHERE id = ANY($1)",
                "UPDATE organizations SET settings = settings WHERE id = ANY($1)",
            ] {
                sqlx::query(sql).bind(&ids[..7]).execute(db.pool()).await.unwrap();
            }
            seen.extend(ids);
        }
        assert_eq!(seen.len(), 60, "{uri}");
    }
}

#[tokio::test]
async fn a_row_that_does_not_fit_a_check_never_stops_the_start() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise").await;
    let add = include_str!("../migrations/20261225110000_workflows_status_check.sql");
    let validate = include_str!("../migrations/20261225110400_validate_checks.sql");
    let state = || async {
        let validated: Option<bool> = sqlx::query_scalar(
            "SELECT convalidated FROM pg_constraint WHERE conname = 'workflows_status_check'",
        )
        .fetch_optional(db.pool())
        .await
        .unwrap();
        validated
    };
    assert_eq!(state().await, Some(true));
    let odd =
        "INSERT INTO workflows (id, organization_id, name, status) VALUES ('odd', $1, 'w', 'odd')";
    assert!(sqlx::query(odd)
        .bind(&t.org)
        .execute(db.pool())
        .await
        .is_err());

    sqlx::raw_sql("ALTER TABLE workflows DROP CONSTRAINT workflows_status_check")
        .execute(db.pool())
        .await
        .unwrap();
    sqlx::query(odd)
        .bind(&t.org)
        .execute(db.pool())
        .await
        .unwrap();
    let pool = db.pool();
    let run = |sql: &'static str| async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    };
    run(add).await;
    assert_eq!(state().await, None, "skipped, not failed");
    // A row that comes in between the two steps.
    sqlx::raw_sql(
        "ALTER TABLE workflows ADD CONSTRAINT workflows_status_check \
         CHECK (status IN ('pending', 'running', 'completed', 'failed', 'cancelled')) NOT VALID",
    )
    .execute(db.pool())
    .await
    .unwrap();
    run(validate).await;
    assert_eq!(state().await, Some(false), "not validated, not failed");
}
