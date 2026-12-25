#![cfg(feature = "docker-tests")]
//! What a client reads in lists and hears by webhook: how a workflow ends, the
//! pages of the worker list, the last run of a schedule, the queues on the
//! dashboard; and the limits that hold when requests arrive together.

mod common;

use std::sync::Arc;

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

const WEBHOOK_TOKEN: &str = "whk_lists_and_outcomes";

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

async fn get(app: &Router, uri: &str, key: &str) -> Value {
    let (status, _, body) = call(app, "GET", uri, key, None).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

/// A webhook that is subscribed, straight in the table: nothing is sent there.
async fn subscribe(app: &Router, key: &str, events: Value) -> (StatusCode, Value) {
    let body = json!({"name": "w", "url": "https://example.com/hook", "events": events});
    let (status, _, body) = call(app, "POST", "/outgoing-webhooks", key, Some(body)).await;
    (status, body)
}

/// The stored deliveries of an organization: event and data, oldest first.
async fn deliveries(pool: &PgPool, org: &str) -> Vec<(String, Value)> {
    sqlx::query_as(
        "SELECT d.event, d.payload->'data' FROM outgoing_webhook_deliveries d \
         JOIN outgoing_webhooks w ON w.id = d.webhook_id \
         WHERE w.organization_id = $1 ORDER BY d.created_at, d.id",
    )
    .bind(org)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Deliveries are stored by tasks of their own: wait for `count`, and then a
/// little for one too many.
async fn settled(pool: &PgPool, org: &str, count: usize) -> Vec<(String, Value)> {
    for _ in 0..200 {
        if deliveries(pool, org).await.len() >= count {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    deliveries(pool, org).await
}

fn of<'a>(rows: &'a [(String, Value)], event: &str) -> Vec<&'a Value> {
    rows.iter()
        .filter(|(e, _)| e == event)
        .map(|(_, data)| data)
        .collect()
}

/// Three steps, the second and third wait for the first.
async fn workflow(app: &Router, key: &str) -> (String, Vec<String>) {
    let body = json!({"name": "nightly", "jobs": [
        {"key": "a", "queue_name": "steps", "payload": {}},
        {"key": "b", "queue_name": "steps", "payload": {}, "depends_on": ["a"]},
        {"key": "c", "queue_name": "steps", "payload": {}, "depends_on": ["a"]},
    ]});
    let (status, _, body) = call(app, "POST", "/workflows", key, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["workflow_id"].as_str().unwrap().to_string();
    let job = |key: &str| {
        body["job_ids"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["key"] == key)
            .unwrap()["job_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    (id, vec![job("a"), job("b"), job("c")])
}

async fn claim(app: &Router, key: &str) -> Value {
    let body = json!({"queue_name": "steps", "worker_id": "w1", "limit": 1});
    let (status, _, body) = call(app, "POST", "/jobs/claim", key, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["jobs"][0].clone()
}

#[tokio::test]
async fn a_cancelled_workflow_is_announced_once_with_its_steps() {
    let db = TestDatabase::new().await;
    let (app, pool) = (app(&db), db.pool());
    let t = tenant(pool, json!({})).await;
    let (status, body) =
        subscribe(&app, &t.key, json!(["workflow.cancelled", "job.cancelled"])).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (id, jobs) = workflow(&app, &t.key).await;
    let running = claim(&app, &t.key).await;
    assert_eq!(running["id"], jobs[0].as_str());
    let uri = format!("/workflows/{id}/cancel");
    let (status, _, body) = call(&app, "POST", &uri, &t.key, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let sched = scheduler(&db);
    sched.update_job_dependencies().await.unwrap();
    // The step that was running fails afterwards; it is not tried again.
    let failed = json!({"worker_id": "w1", "lease_id": running["lease_id"], "error": "no"});
    let uri = format!("/jobs/{}/fail", jobs[0]);
    let (status, _, body) = call(&app, "POST", &uri, &t.key, Some(failed)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sched.update_job_dependencies().await.unwrap();
    sched.update_job_dependencies().await.unwrap();

    let rows = settled(pool, &t.org, 4).await;
    let ended = of(&rows, "workflow.cancelled");
    assert_eq!(ended.len(), 1, "{rows:?}");
    assert_eq!(ended[0]["workflow_id"], id.as_str());
    assert_eq!(ended[0]["status"], "cancelled");
    assert_eq!(ended[0]["name"], "nightly");
    assert_eq!(ended[0]["total_jobs"], 3);
    assert!(ended[0]["completed_at"].is_string(), "{rows:?}");
    let mut steps: Vec<&str> = of(&rows, "job.cancelled")
        .iter()
        .map(|data| {
            assert_eq!(data["reason"], "workflow_cancelled", "{data}");
            assert_eq!(data["workflow_id"], id.as_str(), "{data}");
            data["job_id"].as_str().unwrap()
        })
        .collect();
    steps.sort_unstable();
    let mut all: Vec<&str> = jobs.iter().map(String::as_str).collect();
    all.sort_unstable();
    assert_eq!(steps, all, "each step is announced once");
}

#[tokio::test]
async fn a_workflow_whose_steps_were_cancelled_is_announced_too() {
    let db = TestDatabase::new().await;
    let (app, pool) = (app(&db), db.pool());
    let t = tenant(pool, json!({})).await;
    subscribe(&app, &t.key, json!(["workflow.cancelled"])).await;
    let (id, jobs) = workflow(&app, &t.key).await;
    for job in &jobs {
        let (status, _, body) = call(&app, "DELETE", &format!("/jobs/{job}"), &t.key, None).await;
        assert!(
            status.is_success() || status == StatusCode::CONFLICT,
            "{body}"
        );
    }
    let sched = scheduler(&db);
    for _ in 0..3 {
        sched.update_job_dependencies().await.unwrap();
    }
    assert_eq!(
        get(&app, &format!("/workflows/{id}"), &t.key).await["status"],
        "cancelled"
    );
    let rows = settled(pool, &t.org, 1).await;
    assert_eq!(of(&rows, "workflow.cancelled").len(), 1, "{rows:?}");
}

#[tokio::test]
async fn the_worker_list_has_pages() {
    let db = TestDatabase::new().await;
    let (app, pool) = (app(&db), db.pool());
    let t = tenant(pool, json!({})).await;
    // 130 that report, 20 that are gone, one of a queue the second key may not see.
    sqlx::query(
        "INSERT INTO workers (id, organization_id, queue_name, queue_names, hostname, status, \
                              last_heartbeat, max_concurrent_jobs, current_job_count) \
         SELECT 'w-' || g, $1, CASE WHEN g = 1 THEN 'other' ELSE 'mine' END, \
                ARRAY[CASE WHEN g = 1 THEN 'other' ELSE 'mine' END], 'h', \
                CASE WHEN g > 130 THEN 'offline' ELSE 'healthy' END, \
                NOW() - CASE WHEN g > 130 THEN make_interval(hours => g) ELSE INTERVAL '0' END, 5, 0 \
         FROM generate_series(1, 150) g",
    )
    .bind(&t.org)
    .execute(pool)
    .await
    .unwrap();

    let scoped = key(pool, &t.org, &["mine"]).await;
    for (key, total) in [(&t.key, 150), (&scoped, 149)] {
        let (_, headers, first) = call(&app, "GET", "/workers", key, None).await;
        assert_eq!(first.as_array().unwrap().len(), 100);
        assert_eq!(headers["x-has-more"], "true");
        let mut seen: Vec<String> = Vec::new();
        for offset in (0..total).step_by(40) {
            // Between two pages every worker reports again, in another order.
            sqlx::query("UPDATE workers SET last_heartbeat = clock_timestamp() - random() * INTERVAL '10 seconds' WHERE status = 'healthy'")
                .execute(pool)
                .await
                .unwrap();
            let uri = format!("/workers?limit=40&offset={offset}");
            let (_, headers, page) = call(&app, "GET", &uri, key, None).await;
            let more = if offset + 40 < total { "true" } else { "false" };
            assert_eq!(headers["x-has-more"], more, "{uri}");
            seen.extend(
                page.as_array()
                    .unwrap()
                    .iter()
                    .map(|w| w["id"].as_str().unwrap().to_string()),
            );
        }
        // Those that report come first.
        assert!(
            seen[total - 20..]
                .iter()
                .all(|id| id[2..].parse::<i32>().unwrap() > 130),
            "{seen:?}"
        );
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), total, "a page repeats or skips workers");
    }
    for (query, count) in [
        ("limit=0", 1),
        ("limit=1000", 100),
        ("offset=-5&limit=2", 2),
    ] {
        let page = get(&app, &format!("/workers?{query}"), &t.key).await;
        assert_eq!(page.as_array().unwrap().len(), count, "{query}");
    }
}

#[tokio::test]
async fn a_schedule_says_how_its_last_run_ended() {
    let db = TestDatabase::new().await;
    let (app, pool) = (app(&db), db.pool());
    let t = tenant(pool, json!({})).await;
    let body = json!({"name": "s", "cron_expression": "0 0 1 1 *", "queue_name": "steps", "payload_template": {}});
    let (status, _, body) = call(&app, "POST", "/schedules", &t.key, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let last = || async {
        let one = get(&app, &format!("/schedules/{id}"), &t.key).await;
        let list = get(&app, "/schedules", &t.key).await;
        assert!(
            one.as_object().unwrap().contains_key("last_run_status"),
            "{one}"
        );
        assert_eq!(list[0]["last_run_status"], one["last_run_status"]);
        assert_eq!(list[0]["id"], id.as_str());
        one["last_run_status"].clone()
    };
    assert_eq!(last().await, Value::Null, "never ran");

    let trigger = format!("/schedules/{id}/trigger");
    for (job_status, expected) in [
        ("pending", "running"),
        ("scheduled", "running"),
        ("processing", "running"),
        ("completed", "success"),
        ("deadletter", "failed"),
        ("failed", "failed"),
        ("cancelled", "failed"),
    ] {
        let (status, _, body) = call(&app, "POST", &trigger, &t.key, None).await;
        assert!(status.is_success(), "{body}");
        sqlx::query("UPDATE jobs SET status = $2 WHERE id = $1")
            .bind(body["job_id"].as_str().unwrap())
            .bind(job_status)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(last().await, expected, "{job_status}");
    }
    // Retention took the job of the last run away: nobody knows how it ended.
    sqlx::query("DELETE FROM jobs WHERE organization_id = $1")
        .bind(&t.org)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(last().await, Value::Null, "the job is gone");
    // A run the plan's limits refused made no job.
    sqlx::query(
        "INSERT INTO schedule_runs (id, schedule_id, status, error_message, started_at, completed_at) \
         VALUES (gen_random_uuid()::TEXT, $1, 'failed', 'limit', NOW() + INTERVAL '1 second', NOW())",
    )
    .bind(&id)
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(last().await, "failed", "refused");
}

#[tokio::test]
async fn a_job_in_a_list_says_when_it_changed() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = tenant(db.pool(), json!({})).await;
    let body = json!({"queue_name": "steps", "payload": {}});
    let (_, _, job) = call(&app, "POST", "/jobs", &t.key, Some(body)).await;
    claim(&app, &t.key).await;
    let list = get(&app, "/jobs", &t.key).await;
    let one = get(
        &app,
        &format!("/jobs/{}", job["id"].as_str().unwrap()),
        &t.key,
    )
    .await;
    assert!(one["updated_at"].is_string(), "{one}");
    assert_eq!(list[0]["updated_at"], one["updated_at"], "{list}");
}

#[tokio::test]
async fn the_dashboard_lists_the_busiest_queues_and_counts_offline_workers() {
    let db = TestDatabase::new().await;
    let (app, pool) = (app(&db), db.pool());
    let t = tenant(pool, json!({})).await;
    // 30 quiet queues, two busy ones at the end of the alphabet, a paused one.
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, status, payload) \
         SELECT gen_random_uuid()::TEXT, $1, q.name, q.status, '{}' FROM ( \
             SELECT 'quiet-' || lpad(g::TEXT, 2, '0'), 'completed', 1 FROM generate_series(1, 30) g \
             UNION ALL VALUES ('y-busy', 'pending', 3), ('y-busy', 'processing', 2), \
                              ('z-busiest', 'processing', 9), ('x-later', 'scheduled', 50) \
         ) q(name, status, n), generate_series(1, q.n)",
    )
    .bind(&t.org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO queue_config (id, organization_id, queue_name, enabled) VALUES (gen_random_uuid()::TEXT, $1, 'zz-paused', FALSE)")
        .bind(&t.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO workers (id, organization_id, queue_name, queue_names, hostname, status, last_heartbeat, max_concurrent_jobs) \
         SELECT 'd-' || g, $1, 'q', ARRAY['q'], 'h', \
                (ARRAY['healthy', 'degraded', 'offline', 'offline', 'healthy'])[g], \
                NOW() - (CASE WHEN g > 3 THEN INTERVAL '1 hour' ELSE INTERVAL '0' END), 5 \
         FROM generate_series(1, 5) g",
    )
    .bind(&t.org)
    .execute(pool)
    .await
    .unwrap();

    let body = get(&app, "/dashboard", &t.key).await;
    let queues = body["queues"].as_array().unwrap();
    let names: Vec<&str> = queues.iter().map(|q| q["name"].as_str().unwrap()).collect();
    assert_eq!(queues.len(), 20);
    assert_eq!(
        names[..5],
        ["zz-paused", "z-busiest", "y-busy", "quiet-01", "quiet-02"]
    );
    assert_eq!(
        (&queues[2]["pending"], &queues[2]["processing"]),
        (&json!(3), &json!(2))
    );
    assert_eq!(queues[0]["paused"], true);
    // Two are marked offline, and one has been silent for an hour.
    assert_eq!(
        body["workers"],
        json!({"total": 5, "healthy": 1, "unhealthy": 4, "offline": 3}),
    );
    // A key for some queues sees those only.
    let scoped = key(pool, &t.org, &["y-busy", "quiet-07"]).await;
    let body = get(&app, "/dashboard", &scoped).await;
    let names: Vec<&str> = body["queues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["y-busy", "quiet-07"]);
}

#[tokio::test]
async fn parallel_webhook_deliveries_stay_under_the_active_jobs_limit() {
    let db = TestDatabase::new().await;
    let (app, pool) = (app(&db), db.pool());
    let t = tenant(pool, json!({"max_active_jobs": 3})).await;
    // The queue exists, so that no delivery waits for the lock on new queues.
    sqlx::query("INSERT INTO queue_config (id, organization_id, queue_name) VALUES (gen_random_uuid()::TEXT, $1, 'in')")
        .bind(&t.org)
        .execute(pool)
        .await
        .unwrap();
    let uri = format!("/api/v1/webhooks/{}/custom", t.org);
    let headers = [("X-Webhook-Token", WEBHOOK_TOKEN)];
    let deliver = |n: usize| {
        let body =
            json!({"queue_name": "in", "payload": {"n": n}, "idempotency_key": format!("k{n}")});
        send(&app, "POST", &uri, &headers, Some(body))
    };
    let answers = futures::future::join_all((0..12).map(deliver)).await;
    let taken = answers
        .iter()
        .filter(|(s, _, _)| *s == StatusCode::OK)
        .count();
    let refused = answers
        .iter()
        .filter(|(s, _, _)| *s == StatusCode::TOO_MANY_REQUESTS)
        .count();
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE organization_id = $1")
        .bind(&t.org)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!((taken, refused, jobs), (3, 9, 3), "{answers:?}");
    // What was refused costs nothing of the day's quota.
    let counted: i64 = sqlx::query_scalar("SELECT COALESCE(get_daily_jobs($1), 0)::BIGINT")
        .bind(&t.org)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(counted, 3);
    // A repeated delivery is answered at a full cap too.
    let known = answers
        .iter()
        .position(|(s, _, _)| *s == StatusCode::OK)
        .unwrap();
    let (status, _, body) = deliver(known).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
