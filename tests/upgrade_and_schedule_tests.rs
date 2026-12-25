#![cfg(feature = "docker-tests")]
//! Upgrades beside a server of an older version, deletions that are under way,
//! retention, and schedules that are due.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha384};
use sqlx::migrate::Migrate;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection, PgPool};
use tokio::sync::watch;
use tower::ServiceExt;

use spooled_backend::api::middleware::limits::lock_resource;
use spooled_backend::api::{router, AppState};
use spooled_backend::config::{QueueSettings, Settings, WorkerSettings};
use spooled_backend::db::Database;
use spooled_backend::grpc::proto::queue_service_server::QueueService;
use spooled_backend::grpc::proto::{DequeueRequest, EnqueueRequest};
use spooled_backend::grpc::services::QueueServiceImpl;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;
use spooled_backend::scheduler::Scheduler;

use common::TestDatabase;

const ADMIN: &str = "upgrade-tests-admin";

const JOBS: &str = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1";

struct Tenant {
    org: String,
    key: String,
}

async fn tenant(pool: &PgPool, plan: &str, limits: Value) -> Tenant {
    let org = uuid::Uuid::new_v4().to_string();
    let slug = format!("up-{}", &org[..8]);
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, custom_limits) \
         VALUES ($1, $2, $2, $3, $4 || '{\"rate_limit_requests_per_second\": 100000, \"rate_limit_burst\": 100000}')",
    )
    .bind(&org)
    .bind(&slug)
    .bind(plan)
    .bind(limits)
    .execute(pool)
    .await
    .expect("seed org");
    let key = scoped_key(pool, &org, &["*"]).await;
    Tenant { org, key }
}

async fn scoped_key(pool: &PgPool, org: &str, queues: &[&str]) -> String {
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues) \
         VALUES ($1, $2, $3, $4, $5, 'up', $6)",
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
    let mut settings = Settings::load_for_testing();
    settings.registration.admin_api_key = Some(ADMIN.to_string());
    router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        None,
        Metrics::new(),
        settings,
    ))
}

fn scheduler(pool: &Arc<PgPool>) -> Scheduler {
    Scheduler::new(
        Arc::clone(pool),
        None,
        Arc::new(Metrics::new()),
        Arc::new(OutgoingWebhookService::new((**pool).clone(), 1, 4)),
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
    let text = || Value::String(String::from_utf8_lossy(&bytes).into());
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_else(|_| text()),
    )
}

async fn exec(pool: &PgPool, sql: &'static str, id: &str) {
    sqlx::query(sql).bind(id).execute(pool).await.expect(sql);
}

async fn count(pool: &PgPool, sql: &'static str, id: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect(sql)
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
    panic!("nobody waited for a lock");
}

// ---- upgrades ----

/// The start of one server as `main` does it: a pool, then the migrations.
fn start_server(options: &PgConnectOptions) -> std::thread::JoinHandle<Result<(), String>> {
    let options = options.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let pool = PgPoolOptions::new()
                .max_connections(2)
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

/// A server of an older version waits for the migrations inside one statement,
/// and a concurrent index build waits for every older statement: each waited for
/// the other, and Postgres saw no deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_server_that_starts_during_an_index_build_stops_nobody() {
    let db = TestDatabase::new().await;
    let name = format!("empty_{}", uuid::Uuid::new_v4().simple());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(db.pool())
        .await
        .unwrap();
    let options = (*db.pool.connect_options()).clone().database(&name);
    let server = start_server(&options);

    // The older one comes while the migrations run.
    let mut watcher = sqlx::PgConnection::connect_with(&options).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let running: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
             WHERE l.locktype = 'advisory' AND l.granted AND d.datname = current_database())",
        )
        .fetch_one(&mut watcher)
        .await
        .unwrap();
        if running {
            break;
        }
        assert!(!server.is_finished(), "the migrations were over too soon");
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut older = sqlx::PgConnection::connect_with(&options).await.unwrap();
    let older_start = tokio::spawn(async move { older.lock().await.map(|()| older) });

    let deadline = Instant::now() + Duration::from_secs(90);
    while !server.is_finished() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let finished = server.is_finished();
    watcher.close().await.unwrap();
    older_start.abort();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(db.pool())
    .await
    .unwrap();
    assert!(finished, "the new server and the older one hang");
    assert_eq!(server.join().unwrap(), Ok(()));
}

/// Some files of 2024 lost blank lines at their end after they were released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_of_an_old_release_can_be_upgraded() {
    let db = TestDatabase::new().await;
    let files: [(i64, &str, usize); 4] = [
        (
            20241209000001,
            include_str!("../migrations/20241209000001_initial_schema.sql"),
            1,
        ),
        (
            20241209000011,
            include_str!("../migrations/20241209000011_organization_usage.sql"),
            2,
        ),
        (
            20241212000002,
            include_str!("../migrations/20241212000002_custom_limits.sql"),
            1,
        ),
        (
            20241214000001,
            include_str!("../migrations/20241214000001_fix_email_login_code_length.sql"),
            4,
        ),
    ];
    let set = |version: i64, checksum: Vec<u8>| {
        sqlx::query("UPDATE _sqlx_migrations SET checksum = $2 WHERE version = $1")
            .bind(version)
            .bind(checksum)
            .execute(db.pool())
    };
    for (version, sql, blank_lines) in files {
        let old = format!("{sql}{}", "\n".repeat(blank_lines));
        set(version, Sha384::digest(old.as_bytes()).to_vec())
            .await
            .unwrap();
    }
    let options = (*db.pool.connect_options()).clone();
    let start = || async {
        let server = start_server(&options);
        tokio::task::spawn_blocking(|| server.join().unwrap())
            .await
            .unwrap()
    };
    assert_eq!(start().await, Ok(()));
    for (version, sql, _) in files {
        let stored: Vec<u8> =
            sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = $1")
                .bind(version)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(stored, Sha384::digest(sql.as_bytes()).to_vec(), "{version}");
    }

    // Any other change is still a file somebody edited.
    let edited = Sha384::digest(b"SELECT 1;").to_vec();
    set(20241209000001, edited).await.unwrap();
    let refused = start().await.unwrap_err();
    assert!(refused.contains("20241209000001"), "{refused}");
}

/// Adding a check needs the table for itself for a moment. While a transaction
/// was open on it, every read of the table waited behind that request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_check_does_not_hold_up_readers() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise", json!({})).await;
    for id in ["busy", "read"] {
        sqlx::query("INSERT INTO jobs (id, organization_id, queue_name, payload) VALUES ($1, $2, 'q', '{}')")
            .bind(id)
            .bind(&t.org)
            .execute(db.pool())
            .await
            .unwrap();
    }
    sqlx::raw_sql("ALTER TABLE jobs DROP CONSTRAINT jobs_dependency_mode_check")
        .execute(db.pool())
        .await
        .unwrap();
    let mut open = db.pool().begin().await.unwrap();
    sqlx::query("UPDATE jobs SET priority = 1 WHERE id = 'busy'")
        .execute(&mut *open)
        .await
        .unwrap();

    let pool = Arc::clone(&db.pool);
    let migration = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::raw_sql(include_str!(
            "../migrations/20261225110300_jobs_dependency_mode_check.sql"
        ))
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())
    });
    let (mut slowest, started) = (Duration::ZERO, Instant::now());
    while started.elapsed() < Duration::from_secs(7) {
        let read = Instant::now();
        sqlx::query("SELECT payload FROM jobs WHERE id = 'read'")
            .fetch_one(db.pool())
            .await
            .unwrap();
        slowest = slowest.max(read.elapsed());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    open.rollback().await.unwrap();
    assert!(
        slowest < Duration::from_millis(2_500),
        "a read waited {slowest:?}"
    );
    assert_eq!(migration.await.unwrap(), Ok(()));
    let checks: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pg_constraint WHERE conname = 'jobs_dependency_mode_check'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(checks, 1);
}

// ---- deletions under way ----

/// What a large deletion stores first; its rows go in batches afterwards.
async fn start_deletion(pool: &PgPool, org: &str, queue: Option<&str>) {
    sqlx::query("INSERT INTO pending_deletions (organization_id, queue_name, jobs_until) VALUES ($1, $2, NOW())")
        .bind(org)
        .bind(queue)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_organization_that_is_being_deleted_cannot_be_restored() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let going = tenant(db.pool(), "pro", json!({})).await;
    let retired = tenant(db.pool(), "pro", json!({})).await;
    for t in [&going, &retired] {
        let sql = "UPDATE organizations SET plan_tier = 'deleted' WHERE id = $1";
        exec(db.pool(), sql, &t.org).await;
    }
    start_deletion(db.pool(), &going.org, None).await;
    // The deletion of one of its queues is not the deletion of the organization.
    start_deletion(db.pool(), &retired.org, Some("q")).await;

    let restore = Some(json!({"plan_tier": "pro"}));
    let uri = |t: &Tenant| format!("/api/v1/admin/organizations/{}", t.org);
    let (status, body) = call(&app, "PATCH", &uri(&going), ADMIN, restore.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (_, org) = call(&app, "GET", &uri(&going), ADMIN, None).await;
    assert_eq!(org["plan_tier"], "deleted", "{org}");
    assert_eq!(org["deleting"], true, "{org}");

    let (status, body) = call(&app, "PATCH", &uri(&retired), ADMIN, restore).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, org) = call(&app, "GET", &uri(&retired), ADMIN, None).await;
    assert_eq!(org["plan_tier"], "pro", "{org}");
    assert!(org.get("deleting").is_none(), "{org}");
}

#[tokio::test]
async fn a_queue_that_is_being_deleted_gives_no_jobs_and_cannot_be_resumed() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), "enterprise", json!({})).await;
    let other = tenant(db.pool(), "enterprise", json!({})).await;
    for t in [&t, &other] {
        let new = Some(json!({"queue_name": "big", "payload": {}}));
        let (status, _) = call(&app, "POST", "/api/v1/jobs", &t.key, new).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = call(&app, "POST", "/api/v1/queues/big/pause", &t.key, None).await;
        assert_eq!(status, StatusCode::OK);
    }
    start_deletion(db.pool(), &t.org, Some("big")).await;

    let config = "/api/v1/queues/big/config";
    let enable = Some(json!({"enabled": true}));
    for (method, uri, body) in [
        ("POST", "/api/v1/queues/big/resume", None),
        ("PUT", config, enable),
    ] {
        let (status, answer) = call(&app, method, uri, &t.key, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}: {answer}");
        assert!(answer.to_string().contains("being deleted"), "{answer}");
        // The same queue name of somebody else.
        let (status, answer) = call(&app, method, uri, &other.key, body).await;
        assert_eq!(status, StatusCode::OK, "{method} {uri}: {answer}");
    }
    let retries = Some(json!({"max_retries": 5}));
    let (status, answer) = call(&app, "PUT", config, &t.key, retries).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["enabled"], false, "{answer}");

    // Resumed by a server that does not know deletions.
    let sql = "UPDATE queue_config SET enabled = TRUE WHERE organization_id = $1";
    exec(db.pool(), sql, &t.org).await;
    let claim = json!({"queue_name": "big", "worker_id": "w", "limit": 5});
    let rest = |key: String| {
        let (app, claim) = (app.clone(), claim.clone());
        async move {
            let (_, body) = call(&app, "POST", "/api/v1/jobs/claim", &key, Some(claim)).await;
            body["jobs"].as_array().map_or(0, Vec::len)
        }
    };
    assert_eq!(rest(t.key.clone()).await, 0);
    let service = grpc_service(&db);
    let dequeue = DequeueRequest {
        queue_name: "big".into(),
        worker_id: "w".into(),
        batch_size: 5,
        lease_duration_secs: 30,
    };
    let jobs = |key: String| {
        let (service, dequeue) = (service.clone(), dequeue.clone());
        async move {
            let answer = service.dequeue(grpc(&key, dequeue)).await.unwrap();
            answer.into_inner().jobs.len()
        }
    };
    assert_eq!(jobs(t.key.clone()).await, 0);
    assert_eq!(rest(other.key.clone()).await, 1);
    exec(
        db.pool(),
        "DELETE FROM pending_deletions WHERE organization_id = $1",
        &t.org,
    )
    .await;
    assert_eq!(jobs(t.key.clone()).await, 1);
}

// ---- limits over gRPC ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_that_passes_names_its_wait_over_grpc() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "starter", json!({})).await;
    let mut holder = db.pool().begin().await.unwrap();
    lock_resource(&mut holder, &t.org, "active_jobs")
        .await
        .unwrap();
    let enqueue = EnqueueRequest {
        queue_name: "q".into(),
        ..Default::default()
    };
    let refused = grpc_service(&db)
        .enqueue(grpc(&t.key, enqueue))
        .await
        .unwrap_err();
    holder.rollback().await.unwrap();
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    let wait = refused.metadata().get("retry-after");
    assert_eq!(wait, Some(&"1".parse().unwrap()), "{refused:?}");
}

// ---- retention ----

/// `n` completed jobs that finished `days` ago.
async fn old_jobs(pool: &PgPool, org: &str, n: i32, days: i32) {
    sqlx::query(
        "INSERT INTO jobs (organization_id, queue_name, status, payload, created_at, updated_at, completed_at) \
         SELECT $1, 'old', 'completed', '{}', t, t, t \
         FROM (SELECT NOW() - $3 * INTERVAL '1 day' - g * INTERVAL '1 second' AS t \
               FROM generate_series(1, $2) g) x",
    )
    .bind(org)
    .bind(n)
    .bind(days)
    .execute(pool)
    .await
    .unwrap();
}

/// The first organization with a full batch got every pass for itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_retention_pass_reaches_every_organization() {
    let db = TestDatabase::new().await;
    let large = tenant(db.pool(), "free", json!({})).await;
    let small = tenant(db.pool(), "free", json!({})).await;
    let pro = tenant(db.pool(), "pro", json!({})).await;
    old_jobs(db.pool(), &large.org, 12_000, 4).await;
    for t in [&small, &pro] {
        old_jobs(db.pool(), &t.org, 3, 4).await;
    }
    scheduler(&db.pool).cleanup_stale_workers().await.unwrap();
    assert_eq!(count(db.pool(), JOBS, &small.org).await, 0);
    assert_eq!(count(db.pool(), JOBS, &large.org).await, 0);
    assert_eq!(
        count(db.pool(), JOBS, &pro.org).await,
        3,
        "its plan keeps 30 days"
    );
}

/// The setting showed in the usage of an organization, and jobs were deleted at
/// the built-in age all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_retention_settings_of_a_plan_are_applied() {
    const CHILD: &str = "RETENTION_SETTINGS_CHILD";
    if std::env::var(CHILD).is_err() {
        // The settings are read once per process.
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "the_retention_settings_of_a_plan_are_applied"])
            .env(CHILD, "1")
            .env("SPOOLED_PLAN_FREE_JOB_RETENTION_DAYS", "30")
            .env(
                "SPOOLED_PLAN_PRO_LIMITS_JSON",
                r#"{"job_retention_days": 2}"#,
            )
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&run.stdout);
        assert!(run.status.success(), "{output}");
        return;
    }
    let db = TestDatabase::new().await;
    let free = tenant(db.pool(), "free", json!({})).await;
    let pro = tenant(db.pool(), "pro", json!({})).await;
    let own = tenant(db.pool(), "pro", json!({"job_retention_days": 10})).await;
    for t in [&free, &pro, &own] {
        old_jobs(db.pool(), &t.org, 1, 4).await;
        old_jobs(db.pool(), &t.org, 1, 31).await;
    }
    scheduler(&db.pool).cleanup_stale_workers().await.unwrap();
    assert_eq!(count(db.pool(), JOBS, &free.org).await, 1, "30 days");
    assert_eq!(count(db.pool(), JOBS, &pro.org).await, 0, "2 days");
    assert_eq!(
        count(db.pool(), JOBS, &own.org).await,
        1,
        "10 days of its own"
    );
}

// ---- schedules ----

/// An active schedule of the queue `cron`, due since `due` seconds.
async fn schedule(pool: &PgPool, org: &str, cron: &str, due: i32) -> String {
    sqlx::query_scalar(
        "INSERT INTO schedules (id, organization_id, name, cron_expression, timezone, queue_name, \
                                payload_template, is_active, next_run_at) \
         VALUES (gen_random_uuid()::TEXT, $1, 's', $2, 'UTC', 'cron', '{}', TRUE, \
                 NOW() - make_interval(secs => $3)) RETURNING id",
    )
    .bind(org)
    .bind(cron)
    .bind(due)
    .fetch_one(pool)
    .await
    .unwrap()
}

const YEARLY: &str = "0 0 0 1 1 *";

async fn next_run(pool: &PgPool, id: &str) -> Option<DateTime<Utc>> {
    sqlx::query_scalar("SELECT next_run_at FROM schedules WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// One pass took a hundred due schedules of everybody, in no order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_due_schedule_fires_and_nobody_waits_for_a_large_tenant() {
    let db = TestDatabase::new().await;
    let large = tenant(db.pool(), "enterprise", json!({})).await;
    for _ in 0..350 {
        schedule(db.pool(), &large.org, YEARLY, 60).await;
    }
    let mut others = Vec::new();
    for _ in 0..5 {
        let t = tenant(db.pool(), "enterprise", json!({})).await;
        // Due after all of the large tenant's.
        schedule(db.pool(), &t.org, YEARLY, 1).await;
        others.push(t);
    }
    scheduler(&db.pool).process_cron_schedules().await.unwrap();
    assert_eq!(count(db.pool(), JOBS, &large.org).await, 350);
    let runs = "SELECT COUNT(*) FROM schedule_runs r JOIN schedules s ON s.id = r.schedule_id \
                WHERE s.organization_id = $1 AND r.status = 'completed'";
    assert_eq!(count(db.pool(), runs, &large.org).await, 350);
    for t in &others {
        assert_eq!(count(db.pool(), JOBS, &t.org).await, 1);
        let before = "SELECT COUNT(*) FROM jobs l, jobs o \
                      WHERE o.organization_id = $1 AND l.organization_id <> o.organization_id \
                        AND l.created_at < o.created_at";
        let before = count(db.pool(), before, &t.org).await;
        assert!(before < 100, "{before} jobs of others came first");
    }
}

/// `*/5 * * * * *` was accepted and ran every ten seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schedule_of_every_second_fires_every_second() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise", json!({})).await;
    schedule(db.pool(), &t.org, "* * * * * *", 0).await;
    let (stop, stopped) = watch::channel(false);
    let running = scheduler(&db.pool);
    let task = tokio::spawn(async move { running.run(stopped).await.unwrap() });
    let started = Instant::now();
    tokio::time::sleep(Duration::from_secs(8)).await;
    let fired = count(db.pool(), JOBS, &t.org).await;
    let seconds = started.elapsed().as_secs() as i64;
    stop.send(true).unwrap();
    task.await.unwrap();
    // A loaded machine may cost some; every tenth second is far from it.
    assert!(fired >= seconds / 2, "{fired} jobs in {seconds} s");
    assert!(fired <= seconds + 2, "{fired} jobs in {seconds} s");
}

/// Saving a schedule in the seconds after it became due dropped that run.
#[tokio::test]
async fn saving_or_resuming_a_schedule_keeps_a_run_that_is_due() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), "enterprise", json!({})).await;
    let id = schedule(db.pool(), &t.org, YEARLY, 5).await;
    let due = next_run(db.pool(), &id).await;
    let uri = format!("/api/v1/schedules/{id}");
    let same =
        json!({"name": "new", "cron_expression": YEARLY, "timezone": "UTC", "is_active": true});
    let (status, body) = call(&app, "PUT", &uri, &t.key, Some(same)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "new");
    assert_eq!(next_run(db.pool(), &id).await, due, "after a save");
    let resume = format!("{uri}/resume");
    let (status, body) = call(&app, "POST", &resume, &t.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(next_run(db.pool(), &id).await, due, "after a resume");

    // A new time counts from now, and so does the end of a pause.
    let new = Some(json!({"cron_expression": "0 0 0 2 1 *"}));
    call(&app, "PUT", &uri, &t.key, new).await;
    assert!(next_run(db.pool(), &id).await > Some(Utc::now()));
    let sql = "UPDATE schedules SET is_active = FALSE, next_run_at = NOW() - INTERVAL '1 hour' WHERE id = $1";
    exec(db.pool(), sql, &id).await;
    call(&app, "POST", &resume, &t.key, None).await;
    assert!(next_run(db.pool(), &id).await > Some(Utc::now()));
}

/// "Run now" took the queue before the schedule, and "resume" the other way round:
/// one of the two ended in a deadlock and answered 500.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_a_schedule_now_takes_the_schedule_before_its_queue() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), "enterprise", json!({})).await;
    let id = schedule(db.pool(), &t.org, YEARLY, 0).await;
    // Nothing else is in its queue, so the queue counts as new while it is paused.
    let pause = "UPDATE schedules SET is_active = FALSE WHERE id = $1";
    exec(db.pool(), pause, &id).await;

    let mut resume = db.pool().begin().await.unwrap();
    sqlx::query("SELECT 1 FROM schedules WHERE id = $1 FOR UPDATE")
        .bind(&id)
        .execute(&mut *resume)
        .await
        .unwrap();
    let (uri, key, run_now) = (
        format!("/api/v1/schedules/{id}/trigger"),
        t.key.clone(),
        app.clone(),
    );
    let task = tokio::spawn(async move { call(&run_now, "POST", &uri, &key, None).await });
    blocked_or_done(db.pool(), &task).await;
    sqlx::query("SET LOCAL lock_timeout = '3s'")
        .execute(&mut *resume)
        .await
        .unwrap();
    spooled_backend::api::middleware::limits::lock_resource(&mut resume, &t.org, "queues")
        .await
        .expect("the queues are free while the schedule is not");
    resume.commit().await.unwrap();
    let (status, body) = task.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A database that is read-only during a failover, or out of space, says nothing
/// about the request. Workers took the 500 for a verdict on the result of a job.
#[tokio::test]
async fn a_database_that_takes_no_changes_answers_503() {
    async fn refused(pool: &PgPool, sql: &'static str) -> axum::response::Response {
        let mut tx = pool.begin().await.unwrap();
        sqlx::raw_sql("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await
            .unwrap();
        let e = sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap_err();
        axum::response::IntoResponse::into_response(spooled_backend::error::AppError::from(e))
    }
    let db = TestDatabase::new().await;
    for sql in [
        "UPDATE jobs SET priority = 1",
        "DO $$ BEGIN RAISE EXCEPTION 'could not extend file' USING ERRCODE = '53100'; END $$",
    ] {
        let answer = refused(db.pool(), sql).await;
        assert_eq!(answer.status(), StatusCode::SERVICE_UNAVAILABLE, "{sql}");
        assert_eq!(answer.headers()["retry-after"], "5");
    }
    let broken = refused(db.pool(), "SELECT no_such_column FROM jobs").await;
    assert_eq!(broken.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

/// A fire that was refused stored its next run after it had given the schedule
/// back, over whatever had been saved in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_fire_does_not_undo_a_change_of_the_schedule() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), "enterprise", json!({"max_jobs_per_day": 0})).await;
    let id = schedule(db.pool(), &t.org, "0 0 * * *", 5).await;
    sqlx::raw_sql(
        "CREATE FUNCTION slow_run() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_sleep(2); RETURN NEW; END $$; \
         CREATE TRIGGER slow_run BEFORE INSERT ON schedule_runs \
         FOR EACH ROW EXECUTE FUNCTION slow_run()",
    )
    .execute(db.pool())
    .await
    .unwrap();
    let cron = scheduler(&db.pool);
    let pass = tokio::spawn(async move { cron.process_cron_schedules().await.unwrap() });
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let uri = format!("/api/v1/schedules/{id}");
    let new = Some(json!({"cron_expression": YEARLY}));
    let (status, saved) = call(&app, "PUT", &uri, &t.key, new).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    pass.await.unwrap();
    let saved: DateTime<Utc> = serde_json::from_value(saved["next_run_at"].clone()).unwrap();
    assert_eq!(next_run(db.pool(), &id).await, Some(saved));
    let failed = "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id = $1 AND status = 'failed'";
    assert_eq!(count(db.pool(), failed, &id).await, 1);
}

/// The scheduler counted the active jobs before its transaction, not in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schedule_does_not_overshoot_the_active_jobs_cap() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise", json!({"max_active_jobs": 1})).await;
    let id = schedule(db.pool(), &t.org, YEARLY, 5).await;
    // An enqueue that has the last place and has not committed yet.
    let mut enqueue = db.pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO jobs (organization_id, queue_name, payload) VALUES ($1, 'cron', '{}')",
    )
    .bind(&t.org)
    .execute(&mut *enqueue)
    .await
    .unwrap();
    lock_resource(&mut enqueue, &t.org, "active_jobs")
        .await
        .unwrap();
    let cron = scheduler(&db.pool);
    let pass = tokio::spawn(async move { cron.process_cron_schedules().await.unwrap() });
    blocked_or_done(db.pool(), &pass).await;
    enqueue.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(count(db.pool(), JOBS, &t.org).await, 1);
    let failed = "SELECT COUNT(*) FROM schedule_runs WHERE schedule_id = $1 \
                  AND status = 'failed' AND error_message LIKE '%active%'";
    assert_eq!(count(db.pool(), failed, &id).await, 1);
    let used =
        "SELECT jobs_created_today::BIGINT FROM organization_usage WHERE organization_id = $1";
    assert_eq!(
        count(db.pool(), used, &t.org).await,
        0,
        "nothing was used up"
    );
    assert!(next_run(db.pool(), &id).await > Some(Utc::now()));
}

/// A schedule that cannot be read must not keep the ones after it from firing,
/// nor the pass from ending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_schedule_that_fails_does_not_stop_the_others() {
    let db = TestDatabase::new().await;
    let t = tenant(db.pool(), "enterprise", json!({})).await;
    let bad = schedule(db.pool(), &t.org, YEARLY, 60).await;
    schedule(db.pool(), &t.org, YEARLY, 5).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION no_run() RETURNS TRIGGER LANGUAGE plpgsql AS $$ \
         BEGIN IF NEW.schedule_id = '{bad}' THEN RAISE EXCEPTION 'no'; END IF; RETURN NEW; END $$; \
         CREATE TRIGGER no_run BEFORE INSERT ON schedule_runs \
         FOR EACH ROW EXECUTE FUNCTION no_run()"
    )))
    .execute(db.pool())
    .await
    .unwrap();
    let cron = scheduler(&db.pool);
    let pass = tokio::time::timeout(Duration::from_secs(60), cron.process_cron_schedules()).await;
    assert!(pass.is_ok(), "the pass does not end");
    assert_eq!(count(db.pool(), JOBS, &t.org).await, 1);
    assert!(
        next_run(db.pool(), &bad).await < Some(Utc::now()),
        "it stays due"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schedule_can_move_to_another_queue() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), "enterprise", json!({"max_queues": 2})).await;
    let id = schedule(db.pool(), &t.org, YEARLY, -600).await;
    let uri = format!("/api/v1/schedules/{id}");
    let to = |queue: &str| Some(json!({"queue_name": queue}));
    let (status, body) = call(&app, "PUT", &uri, &t.key, to("reports")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["queue_name"], "reports");
    let (status, body) = call(&app, "PUT", &uri, &t.key, to("no spaces")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // The rules of a new schedule: the key's queues and the plan's limit.
    let scoped = scoped_key(db.pool(), &t.org, &["reports"]).await;
    let (status, body) = call(&app, "PUT", &uri, &scoped, to("secret")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let new = Some(json!({"queue_name": "a", "payload": {}}));
    call(&app, "POST", "/api/v1/jobs", &t.key, new).await;
    let (status, body) = call(&app, "PUT", &uri, &t.key, to("third")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    let (status, body) = call(&app, "PUT", &uri, &t.key, to("a")).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Out of the key's queues a schedule does not exist, whatever is asked of it.
    let (status, body) = call(&app, "POST", &format!("{uri}/trigger"), &scoped, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let tags = json!({"t": "x".repeat(70_000)});
    let (status, body) = call(&app, "PUT", &uri, &t.key, Some(json!({"tags": tags}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}
