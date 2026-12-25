#![cfg(feature = "docker-tests")]
//! The place of a worker that vanished, a retry that loses a deadlock, what a
//! dead-lettered job leaves behind, and how the server writes its log.

mod common;

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;

use spooled_backend::api::{router, AppState};
use spooled_backend::config::Settings;
use spooled_backend::db::Database;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;
use spooled_backend::scheduler::Scheduler;

use common::TestDatabase;

const WEBHOOK_TOKEN: &str = "whk_places_and_conflicts";

struct Tenant {
    org: String,
    key: String,
}

async fn tenant(pool: &PgPool, limits: Value) -> Tenant {
    let org = uuid::Uuid::new_v4().to_string();
    let slug = format!("list-{}", &org[..8]);
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, custom_limits, settings) \
         VALUES ($1, $2, $2, 'pro', \
                 $3 || '{\"rate_limit_requests_per_second\": 100000, \"rate_limit_burst\": 100000}', \
                 jsonb_build_object('webhook_token', $4::TEXT))",
    )
    .bind(&org)
    .bind(&slug)
    .bind(limits)
    .bind(WEBHOOK_TOKEN)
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
         VALUES ($1, $2, $3, $4, $5, 'lists', $6)",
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

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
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
    let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| text());
    (status, headers, body)
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let bearer = format!("Bearer {key}");
    let uri = format!("/api/v1{uri}");
    send(app, method, &uri, &[("Authorization", &bearer)], body).await
}

async fn register(app: &Router, key: &str, id: &str) -> StatusCode {
    let body = json!({"queue_name": "q", "hostname": "h", "worker_id": id});
    call(app, "POST", "/workers/register", key, Some(body))
        .await
        .0
}

#[tokio::test]
async fn a_worker_that_vanished_frees_its_place_after_90_seconds() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), json!({"max_workers": 1})).await;
    assert_eq!(register(&app, &t.key, "first").await, StatusCode::CREATED);
    let silent = |seconds: i32| {
        sqlx::query(
            "UPDATE workers SET last_heartbeat = NOW() - make_interval(secs => $2) \
             WHERE organization_id = $1",
        )
        .bind(&t.org)
        .bind(seconds)
        .execute(db.pool())
    };
    // Under its own id it is back at once, under a new one it has to wait.
    silent(5).await.unwrap();
    assert_eq!(register(&app, &t.key, "first").await, StatusCode::CREATED);
    silent(80).await.unwrap();
    assert_eq!(
        register(&app, &t.key, "second").await,
        StatusCode::TOO_MANY_REQUESTS
    );
    silent(95).await.unwrap();
    assert_eq!(register(&app, &t.key, "second").await, StatusCode::CREATED);
}

/// The deadlock of a retry that waits for the lock of the active jobs, held by
/// somebody who then wants the row that the retry holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_that_loses_a_deadlock_for_the_job_limit_runs_again() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), json!({"max_active_jobs": 10})).await;
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload) \
         VALUES ('dead', $1, 'q', 'deadletter', '{}')",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    let mut other = db.pool().begin().await.unwrap();
    // Postgres ends the one that looks for a deadlock first.
    sqlx::query("SET LOCAL deadlock_timeout = '20s'")
        .execute(&mut *other)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('res_limit:' || $1 || ':active_jobs'))")
        .bind(&t.org)
        .execute(&mut *other)
        .await
        .unwrap();
    let retry = tokio::spawn({
        let (app, key) = (app.clone(), t.key.clone());
        async move { call(&app, "POST", "/jobs/dead/retry", &key, None).await }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    sqlx::query("UPDATE jobs SET updated_at = NOW() WHERE id = 'dead'")
        .execute(&mut *other)
        .await
        .expect("the retry is the one that loses");
    other.commit().await.unwrap();
    let (status, _, body) = retry.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A dead-lettered job is a job with that status; the table that kept a copy of its
/// payload is not written any more. And the history of a claim is complete.
#[tokio::test]
async fn a_dead_lettered_job_leaves_no_copy() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), json!({})).await;
    for n in 0..3 {
        let job = json!({"queue_name": "q", "payload": {"n": n}, "max_retries": 0});
        let (status, _, body) = call(&app, "POST", "/jobs", &t.key, Some(job)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    assert_eq!(register(&app, &t.key, "w").await, StatusCode::CREATED);
    let claim = json!({"queue_name": "q", "worker_id": "w", "limit": 3});
    let (status, _, claimed) = call(&app, "POST", "/jobs/claim", &t.key, Some(claim)).await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    let jobs = claimed["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 3, "{claimed}");
    for job in jobs {
        let (id, lease) = (job["id"].as_str().unwrap(), &job["lease_id"]);
        let history: Vec<Value> = sqlx::query_scalar(
            "SELECT details FROM job_history WHERE job_id = $1 AND event_type = 'processing'",
        )
        .bind(id)
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(history.len(), 1, "{history:?}");
        assert_eq!(history[0]["worker_id"], "w");
        assert_eq!(&history[0]["lease_id"], lease);
        assert_eq!(history[0]["organization_id"], json!(t.org));
        let failed = json!({"worker_id": "w", "lease_id": lease, "error": "no"});
        let uri = format!("/jobs/{id}/fail");
        let (status, _, body) = call(&app, "POST", &uri, &t.key, Some(failed)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (_, _, dead) = call(&app, "GET", "/jobs/dlq", &t.key, None).await;
    assert_eq!(dead.as_array().map(Vec::len), Some(3), "{dead}");
    // A lease that ended with its last try, and a job past its time.
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload, retry_count, max_retries, \
                           lease_id, lease_expires_at, assigned_worker_id, expires_at) VALUES \
         ('expired', $1, 'q', 'processing', '{}', 1, 1, 'l', NOW() - INTERVAL '1 minute', 'w', NULL), \
         ('late', $1, 'q', 'pending', '{}', 1, 3, NULL, NULL, NULL, NOW() - INTERVAL '1 minute')",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let scheduler = scheduler(&db);
    let running = tokio::spawn(async move { scheduler.run(stopped).await });
    let mut dead = 0;
    for _ in 0..600 {
        dead =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs WHERE status = 'deadletter'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        if dead == 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    stop.send(true).unwrap();
    let _ = running.await;
    assert_eq!(dead, 5);
    let copies: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dead_letter_queue")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(copies, 0);
}

/// The indexes that were dropped, and what serves their statements now.
#[tokio::test]
async fn dropped_indexes_are_not_missed() {
    let db = TestDatabase::new().await;
    let mut tx = db.pool().begin().await.unwrap();
    for index in [
        "idx_jobs_priority",
        "idx_organizations_verified_billing_email",
        "idx_workflows_unannounced_outcome",
    ] {
        let there: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
            .bind(index)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert!(!there, "{index}");
    }
    // Which index can serve a statement, whatever the few rows here cost.
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (statement, index) in [
        (
            "SELECT id FROM organizations WHERE lower(billing_email) = 'a@example.com' \
             AND billing_email_verified_at IS NOT NULL AND plan_tier <> 'deleted' \
             ORDER BY billing_email_verified_at ASC, id ASC LIMIT 1",
            "uq_organizations_login_email",
        ),
        // The pass of 0.1.134, which runs on while its servers are replaced.
        (
            "SELECT id FROM workflows WHERE status IN ('completed', 'failed') \
             AND announced_completed_at IS DISTINCT FROM completed_at \
             AND completed_at > NOW() - INTERVAL '1 hour' ORDER BY completed_at LIMIT 500",
            "idx_workflows_unannounced_end",
        ),
    ] {
        let plan: Vec<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("EXPLAIN {statement}")))
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert!(plan.join("\n").contains(index), "{}", plan.join("\n"));
    }
}

/// The first lines of a server that has no database to connect to.
fn first_lines(settings: &[(&str, &str)]) -> (String, String) {
    let mut server = Command::new(env!("CARGO_BIN_EXE_spooled-backend"));
    server
        .current_dir(std::env::temp_dir())
        .env("DATABASE_URL", "postgres://nobody@127.0.0.1:1/none")
        .env("DATABASE_ACQUIRE_TIMEOUT_SECS", "1")
        .env("RUST_ENV", "development")
        .env("RUST_LOG", "info")
        .env_remove("JSON_LOGS");
    for (name, value) in settings {
        server.env(name, value);
    }
    let output = server.output().expect("start the server");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (text(&output.stdout), text(&output.stderr))
}

#[test]
fn the_log_is_json_unless_it_is_switched_off() {
    for (settings, json) in [
        (vec![], true),
        (vec![("JSON_LOGS", "true")], true),
        (vec![("JSON_LOGS", "false")], false),
    ] {
        let (out, _) = first_lines(&settings);
        let line = out.lines().next().unwrap_or_default();
        assert!(line.contains("Starting Spooled Backend"), "{out}");
        let is_json = serde_json::from_str::<Value>(line).is_ok();
        assert_eq!(is_json, json, "{settings:?}: {line}");
        assert!(
            !line.contains('\u{1b}'),
            "colours outside a terminal: {line}"
        );
    }
    let (_, err) = first_lines(&[("JSON_LOGS", "flase")]);
    assert!(err.contains("JSON_LOGS must be true or false"), "{err}");
}

#[test]
fn a_setting_that_does_nothing_does_not_stop_the_start() {
    for value in ["0", "five"] {
        let (out, err) = first_lines(&[("WORKER_FALLBACK_POLL_INTERVAL_SECS", value)]);
        assert!(out.contains("Configuration loaded"), "{out}{err}");
    }
}
