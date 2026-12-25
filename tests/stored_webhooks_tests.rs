#![cfg(feature = "docker-tests")]
//! Outgoing webhooks are stored before they are sent: a restart loses none, a
//! receiver that is down for minutes gets them later, and always with the same id.

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use spooled_backend::announce::Announcer;
use spooled_backend::api::{router, AppState};
use spooled_backend::config::{Environment, Settings};
use spooled_backend::db::Database;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::{DeliveryLimits, OutgoingWebhookService};
use spooled_backend::scheduler::Scheduler;

use common::TestDatabase;

struct Tenant {
    org_id: String,
    key: String,
}

async fn seed_tenant(pool: &sqlx::PgPool) -> Tenant {
    let org_id = uuid::Uuid::new_v4().to_string();
    let slug = format!("sw-{}", &org_id[..8]);
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier) VALUES ($1, $2, $2, 'starter')",
    )
    .bind(&org_id)
    .bind(&slug)
    .execute(pool)
    .await
    .expect("seed org");
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues) \
         VALUES ($1, $2, $3, $4, $5, 'sw', ARRAY[]::TEXT[])",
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

/// One request a receiver got.
#[derive(Clone, Debug)]
struct Got {
    headers: HeaderMap,
    body: Value,
}

impl Got {
    fn id(&self) -> &str {
        self.body["id"].as_str().expect("a delivery id")
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }
}

/// A receiver on this machine. It answers with `status` after `delay`.
#[derive(Clone)]
struct Receiver {
    url: String,
    got: Arc<Mutex<Vec<Got>>>,
    status: Arc<Mutex<u16>>,
}

impl Receiver {
    async fn start(status: u16, delay: Duration) -> Self {
        // http:// to this machine is allowed under the policy of development only.
        spooled_backend::security::set_url_policy_environment(&Environment::Development);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let receiver = Self {
            url: format!("http://{}/hook", listener.local_addr().unwrap()),
            got: Arc::default(),
            status: Arc::new(Mutex::new(status)),
        };
        let app = Router::new()
            .fallback(
                move |State(this): State<Self>, headers: HeaderMap, body: String| async move {
                    let status = *this.status.lock().unwrap();
                    let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                    this.got.lock().unwrap().push(Got { headers, body });
                    tokio::time::sleep(delay).await;
                    StatusCode::from_u16(status).unwrap()
                },
            )
            .with_state(receiver.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        receiver
    }

    fn answer(&self, status: u16) {
        *self.status.lock().unwrap() = status;
    }

    fn got(&self) -> Vec<Got> {
        self.got.lock().unwrap().clone()
    }

    async fn wait_for(&self, count: usize, within: Duration) -> Vec<Got> {
        let deadline = Instant::now() + within;
        while self.got().len() < count && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.got()
    }
}

async fn insert_hook(pool: &sqlx::PgPool, org_id: &str, url: &str) -> String {
    sqlx::query_scalar(
        "INSERT INTO outgoing_webhooks (organization_id, name, url, secret, events) \
         VALUES ($1, 'sw', $2, 'sec', ARRAY['job.created', 'job.completed']) RETURNING id",
    )
    .bind(org_id)
    .bind(url)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn service(db: &TestDatabase) -> Arc<OutgoingWebhookService> {
    Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 5, 16))
}

fn fire(service: &Arc<OutgoingWebhookService>, org_id: &str, job_id: &str) {
    service.spawn_dispatch(
        org_id.to_string(),
        "job.created".to_string(),
        job_id.to_string(),
        json!({"job_id": job_id, "queue_name": "q"}),
    );
}

fn app_with(db: &TestDatabase, webhooks: &Arc<OutgoingWebhookService>) -> Router {
    let mut state = AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        None,
        Metrics::new(),
        Settings::load_for_testing(),
    );
    state.outgoing_webhooks = Arc::clone(webhooks);
    router(state)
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

/// (id, status, attempts) of a webhook's deliveries.
async fn deliveries(pool: &sqlx::PgPool, hook: &str) -> Vec<(String, String, i32)> {
    sqlx::query_as(
        "SELECT id, status, attempts FROM outgoing_webhook_deliveries \
         WHERE webhook_id = $1 ORDER BY created_at, id",
    )
    .bind(hook)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Wait until a webhook's only delivery has this status after this many attempts, and
/// nobody is sending it: an attempt counts from its start.
async fn settled(pool: &sqlx::PgPool, hook: &str, status: &str, attempts: i32) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let rows: Vec<(String, String, i32, bool)> = sqlx::query_as(
            "SELECT id, status, attempts, retry_claimed_at IS NULL \
             FROM outgoing_webhook_deliveries WHERE webhook_id = $1",
        )
        .bind(hook)
        .fetch_all(pool)
        .await
        .unwrap();
        if let [(id, now, made, true)] = rows.as_slice() {
            if now == status && *made == attempts {
                return id.clone();
            }
        }
        assert!(
            Instant::now() < deadline,
            "never {status} after {attempts}: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delivery_is_stored_before_it_is_sent() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::from_secs(2)).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let service = service(&db);
    fire(&service, &tenant.org_id, "j1");
    let got = receiver.wait_for(1, Duration::from_secs(10)).await;
    assert_eq!(got.len(), 1);
    // The receiver has not answered yet.
    let rows = deliveries(db.pool(), &hook).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].0.as_str(), rows[0].1.as_str()),
        (got[0].id(), "pending")
    );
    settled(db.pool(), &hook, "success", 1).await;
}

/// The server stops between two attempts. The next one goes on, with the same id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_loses_no_delivery() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(500, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;

    let before = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    // A pool belongs to the runtime it is used on.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_lazy_with((*db.pool.connect_options()).clone());
    let org_id = tenant.org_id.clone();
    before.spawn(async move {
        let service = Arc::new(OutgoingWebhookService::new(pool, 5, 16));
        fire(&service, &org_id, "j1");
        std::future::pending::<()>().await;
    });
    let id = settled(db.pool(), &hook, "failed", 1).await;
    before.shutdown_background();
    receiver.answer(200);

    // An event of somebody else is all that this server hears of.
    let service = service(&db);
    fire(&service, "somebody else", "j2");
    let got = receiver.wait_for(2, Duration::from_secs(25)).await;
    assert_eq!(got.len(), 2, "the second attempt never came");
    assert_eq!((got[0].id(), got[1].id()), (id.as_str(), id.as_str()));
    let attempts: Vec<&str> = got
        .iter()
        .map(|got| got.header("x-spooled-delivery-attempt"))
        .collect();
    assert_eq!(attempts, ["1", "2"]);
    assert_eq!(settled(db.pool(), &hook, "success", 2).await, id);
}

/// A busy receiver that restarts fails twenty events in a moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_short_outage_does_not_switch_a_webhook_off() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(500, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    // One attempt each, so that every event is a failed delivery at once.
    let service = Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 16));
    for n in 0..30 {
        fire(&service, &tenant.org_id, &format!("j{n}"));
    }
    receiver.wait_for(30, Duration::from_secs(20)).await;
    let health = || {
        sqlx::query_as::<_, (bool, i32, String)>(
            "SELECT enabled, failure_count, COALESCE(last_status, '') FROM outgoing_webhooks WHERE id = $1",
        )
        .bind(&hook)
        .fetch_one(db.pool())
    };
    for _ in 0..200 {
        if health().await.unwrap().1 >= 30 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(health().await.unwrap(), (true, 30, "failed".to_string()));

    // The next success ends the streak.
    receiver.answer(200);
    fire(&service, &tenant.org_id, "ok");
    receiver.wait_for(31, Duration::from_secs(10)).await;
    for _ in 0..200 {
        if health().await.unwrap().1 == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(health().await.unwrap(), (true, 0, "success".to_string()));
}

/// Someone who clicks "retry" while the receiver is still down must not lose the
/// attempts the server makes by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manual_retry_leaves_the_planned_attempts() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(500, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let service = service(&db);
    let app = app_with(&db, &service);
    fire(&service, &tenant.org_id, "j1");
    let id = settled(db.pool(), &hook, "failed", 1).await;

    let retry = format!("/outgoing-webhooks/{hook}/retry/{id}");
    let (status, body) = call(&app, &tenant, "POST", &retry, None).await;
    assert_eq!((status, &body["success"]), (StatusCode::OK, &json!(false)));
    settled(db.pool(), &hook, "failed", 2).await;
    receiver.answer(200);
    let got = receiver.wait_for(3, Duration::from_secs(25)).await;
    assert_eq!(got.len(), 3, "the planned attempt never came");
    settled(db.pool(), &hook, "success", 3).await;
    let ids: HashSet<&str> = got.iter().map(Got::id).collect();
    assert_eq!(ids.len(), 1, "one delivery, one id");
}

/// The webhook a job carries is repeated like the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_webhook_of_a_job_is_repeated() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(503, Duration::ZERO).await;
    let service = service(&db);
    let app = app_with(&db, &service);
    let job = json!({"queue_name": "q", "payload": {}, "completion_webhook": receiver.url,
                     "completion_webhook_secret": "s3cret"});
    let (status, body) = call(&app, &tenant, "POST", "/jobs", Some(job)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let claim = json!({"queue_name": "q", "worker_id": "w1", "limit": 1});
    let (_, body) = call(&app, &tenant, "POST", "/jobs/claim", Some(claim)).await;
    let job = &body["jobs"][0];
    let done = json!({"worker_id": "w1", "lease_id": job["lease_id"], "result": {"n": 1}});
    let path = format!("/jobs/{}/complete", job["id"].as_str().unwrap());
    let (status, body) = call(&app, &tenant, "POST", &path, Some(done)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    receiver.wait_for(1, Duration::from_secs(10)).await;
    receiver.answer(200);
    let got = receiver.wait_for(2, Duration::from_secs(25)).await;
    assert_eq!(got.len(), 2, "there was no second attempt");
    assert_eq!(got[0].id(), got[1].id());
    assert_eq!(got[1].header("x-spooled-delivery-attempt"), "2");
    assert_eq!(got[1].header("x-spooled-event"), "job.completed");
    assert!(!got[1].header("x-spooled-signature").is_empty());
    assert_eq!(got[1].body["data"]["result"]["n"], 1);
    // Nobody can read it, so nothing of it stays: the row held the secret.
    for _ in 0..200 {
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outgoing_webhook_deliveries")
            .fetch_one(db.pool())
            .await
            .unwrap();
        if rows == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the row of the job's webhook is still there");
}

/// A worker that hangs up just after its job was settled had it settled without a
/// word: its repeated call is only told that the job is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_is_announced_although_its_worker_hung_up() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let service = service(&db);
    let app = app_with(&db, &service);
    let events = ["job.completed", "job.failed", "job.cancelled"];
    let hook = insert_hook(db.pool(), &tenant.org_id, "http://127.0.0.1:9/").await;
    sqlx::query("UPDATE outgoing_webhooks SET events = $2 WHERE id = $1")
        .bind(&hook)
        .bind(&events[..])
        .execute(db.pool())
        .await
        .unwrap();
    for event in events {
        let job = json!({"queue_name": "q", "payload": {}, "max_retries": 0});
        let (_, job) = call(&app, &tenant, "POST", "/jobs", Some(job)).await;
        let id = job["id"].as_str().unwrap().to_string();
        let mut request = ("DELETE", format!("/jobs/{id}"), None);
        if event != "job.cancelled" {
            let claim = json!({"queue_name": "q", "worker_id": "w1", "limit": 1});
            let (_, body) = call(&app, &tenant, "POST", "/jobs/claim", Some(claim)).await;
            let mut done = json!({"worker_id": "w1", "lease_id": body["jobs"][0]["lease_id"]});
            let verb = if event == "job.failed" {
                done["error"] = json!("no");
                "fail"
            } else {
                "complete"
            };
            request = ("POST", format!("/jobs/{id}/{verb}"), Some(done));
        }

        // The history row waits, so the job is settled and the call is not answered.
        let mut history = db.pool().begin().await.unwrap();
        sqlx::query("LOCK TABLE job_history IN SHARE MODE")
            .execute(&mut *history)
            .await
            .unwrap();
        let (verb, path, body) = request;
        let hung_up = call(&app, &tenant, verb, &path, body);
        let answer = tokio::time::timeout(Duration::from_secs(2), hung_up).await;
        assert!(answer.is_err(), "{event}: {answer:?}");
        history.commit().await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let stored: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM outgoing_webhook_deliveries WHERE webhook_id = $1 AND event = $2",
            )
            .bind(&hook)
            .bind(event)
            .fetch_one(db.pool())
            .await
            .unwrap();
            if stored == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "{event} was never announced");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The webhook of a job that waits for its next try belongs to nothing that could
/// be switched off with the organization.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_webhook_of_a_job_ends_with_its_organization() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(503, Duration::ZERO).await;
    let service = service(&db);
    let app = app_with(&db, &service);
    let job = json!({"queue_name": "q", "payload": {}, "completion_webhook": receiver.url});
    call(&app, &tenant, "POST", "/jobs", Some(job)).await;
    let claim = json!({"queue_name": "q", "worker_id": "w1", "limit": 1});
    let (_, body) = call(&app, &tenant, "POST", "/jobs/claim", Some(claim)).await;
    let job = &body["jobs"][0];
    let done = json!({"worker_id": "w1", "lease_id": job["lease_id"]});
    let path = format!("/jobs/{}/complete", job["id"].as_str().unwrap());
    call(&app, &tenant, "POST", &path, Some(done)).await;
    receiver.wait_for(1, Duration::from_secs(10)).await;
    let waiting = "SELECT COUNT(*) FROM outgoing_webhook_deliveries \
                   WHERE status = 'failed' AND next_attempt_at IS NOT NULL";
    let deadline = Instant::now() + Duration::from_secs(10);
    while sqlx::query_scalar::<_, i64>(waiting)
        .fetch_one(db.pool())
        .await
        .unwrap()
        == 0
    {
        assert!(Instant::now() < deadline, "no second try is planned");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut conn = db.pool().acquire().await.unwrap();
    spooled_backend::deletions::retire_organization(&mut conn, &tenant.org_id)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outgoing_webhook_deliveries")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(left, 0, "deliveries of a deleted organization");
}

/// Two servers look at the same table.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_servers_send_each_attempt_once() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(500, Duration::from_millis(50)).await;
    insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let servers = [service(&db), service(&db)];
    for n in 0..40 {
        fire(&servers[n % 2], &tenant.org_id, &format!("j{n}"));
    }
    receiver.wait_for(40, Duration::from_secs(20)).await;
    receiver.answer(200);
    receiver.wait_for(80, Duration::from_secs(30)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut attempts: HashMap<String, Vec<String>> = HashMap::new();
    for got in receiver.got() {
        attempts
            .entry(got.id().to_string())
            .or_default()
            .push(got.header("x-spooled-delivery-attempt").to_string());
    }
    assert_eq!(attempts.len(), 40);
    for (id, made) in attempts {
        assert_eq!(made, ["1", "2"], "{id}");
    }
}

#[tokio::test]
async fn a_change_is_checked_like_a_new_webhook() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let app = app_with(&db, &service(&db));
    let path = format!("/outgoing-webhooks/{hook}");
    // Without events it would hear nothing, and say nothing.
    let (status, body) = call(&app, &tenant, "PUT", &path, Some(json!({"events": []}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // 255 characters are allowed, whatever they take in bytes.
    let secret = json!({"secret": "ż".repeat(255)});
    let (status, body) = call(&app, &tenant, "PUT", &path, Some(secret)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let secret = json!({"secret": "ż".repeat(256)});
    let (status, body) = call(&app, &tenant, "PUT", &path, Some(secret)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// The test looks like a delivery, and keeps the fields it had.
#[tokio::test]
async fn the_test_of_a_webhook_has_the_envelope_of_a_delivery() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    sqlx::query("UPDATE outgoing_webhooks SET secret = '' WHERE id = $1")
        .bind(&hook)
        .execute(db.pool())
        .await
        .unwrap();
    let app = app_with(&db, &service(&db));
    let path = format!("/outgoing-webhooks/{hook}/test");
    let (status, body) = call(&app, &tenant, "POST", &path, None).await;
    assert_eq!((status, &body["success"]), (StatusCode::OK, &json!(true)));
    let got = receiver.got().remove(0);
    assert!(uuid::Uuid::parse_str(got.id()).is_ok());
    assert_eq!(got.body["event"], "webhook.test");
    assert!(got.body["created_at"].is_string(), "{}", got.body);
    assert_eq!(got.body["data"]["webhook_id"], hook.as_str());
    assert_eq!(got.body["webhook_id"], hook.as_str());
    assert_eq!(got.body["test"], true);
    assert!(
        got.header("x-spooled-signature").is_empty(),
        "a delivery with an empty secret is not signed either"
    );
}

/// The planned time of a webhook's only delivery, in seconds from now.
async fn planned_in(pool: &sqlx::PgPool, hook: &str) -> Option<f64> {
    sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM next_attempt_at - NOW())::FLOAT8 \
         FROM outgoing_webhook_deliveries WHERE webhook_id = $1",
    )
    .bind(hook)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_attempts_in_half_an_hour_and_then_no_more() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(500, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let service = service(&db);
    let app = app_with(&db, &service);
    fire(&service, &tenant.org_id, "j1");
    for (attempt, wait) in [(1, 10.0), (2, 60.0), (3, 300.0), (4, 1500.0)] {
        settled(db.pool(), &hook, "failed", attempt).await;
        let planned = planned_in(db.pool(), &hook).await.expect("one more");
        assert!(
            planned <= wait && planned > wait - 5.0,
            "{attempt}: {planned}"
        );
        let path = format!("/outgoing-webhooks/{hook}/deliveries");
        let (_, body) = call(&app, &tenant, "GET", &path, None).await;
        assert!(body[0]["next_attempt_at"].is_string(), "{body}");
        assert!(body[0]["delivered_at"].is_null(), "{body}");
        let failures: i32 =
            sqlx::query_scalar("SELECT failure_count FROM outgoing_webhooks WHERE id = $1")
                .bind(&hook)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(failures, 0, "a delivery that goes on has not failed yet");
        sqlx::query("UPDATE outgoing_webhook_deliveries SET next_attempt_at = NOW()")
            .execute(db.pool())
            .await
            .unwrap();
    }
    settled(db.pool(), &hook, "failed", 5).await;
    assert_eq!(planned_in(db.pool(), &hook).await, None);
    assert_eq!(receiver.got().len(), 5);
}

/// What a server had in hand when it died is sent again, but not while it may
/// still be at it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_dead_server_had_taken_is_sent_by_the_next_one() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    for (id, taken) in [("fresh", "30 seconds"), ("stale", "3 minutes")] {
        sqlx::query(
            "INSERT INTO outgoing_webhook_deliveries \
                (id, webhook_id, event, payload, status, attempts, next_attempt_at, \
                 retry_claim_token, retry_claimed_at) \
             VALUES ($1, $2, 'job.created', \
                 jsonb_build_object('id', $1::TEXT, 'event', 'job.created', 'data', '{}'::JSONB), \
                 'pending', 1, NOW() - INTERVAL '5 minutes', 1, NOW() - $3::TEXT::INTERVAL)",
        )
        .bind(id)
        .bind(&hook)
        .bind(taken)
        .execute(db.pool())
        .await
        .unwrap();
    }
    // Nothing happens in this process but the start.
    let service = service(&db);
    service.start();
    let got = receiver.wait_for(1, Duration::from_secs(10)).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].id(), "stale");
    assert_eq!(got[0].header("x-spooled-delivery-attempt"), "2");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        receiver.got().len(),
        1,
        "the other server may still send it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_webhook_that_failed_for_a_day_is_switched_off_with_the_reason() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(500, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let service = Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 16));
    let app = app_with(&db, &service);
    let path = format!("/outgoing-webhooks/{hook}");
    let streak = |count: i32, since: &'static str| {
        sqlx::query(
            "WITH counted AS (UPDATE outgoing_webhooks SET failure_count = $2 WHERE id = $1) \
             INSERT INTO outgoing_webhook_health (webhook_id, failing_since) \
             VALUES ($1, NOW() - $3::TEXT::INTERVAL) \
             ON CONFLICT (webhook_id) DO UPDATE SET failing_since = EXCLUDED.failing_since",
        )
        .bind(&hook)
        .bind(count)
        .bind(since)
        .execute(db.pool())
    };
    // One more failure, and the webhook after it.
    let next = |count: i64| {
        let (app, tenant, path, service) = (&app, &tenant, &path, &service);
        async move {
            fire(service, &tenant.org_id, "j");
            for _ in 0..500 {
                let (_, body) = call(app, tenant, "GET", path, None).await;
                if body["failure_count"] == count {
                    return body;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("never {count} failures");
        }
    };
    // A day, but only 19 deliveries.
    streak(18, "30 hours").await.unwrap();
    let body = next(19).await;
    assert_eq!(body["enabled"], true);
    assert_eq!(body["disabled_reason"], Value::Null);
    // Enough deliveries, but not a day.
    streak(40, "23 hours").await.unwrap();
    assert_eq!(next(41).await["enabled"], true);
    // 0.1.133 ended the streak and left the time of the old one.
    streak(0, "90 days").await.unwrap();
    next(1).await;
    let since: bool = sqlx::query_scalar(
        "SELECT failing_since > NOW() - INTERVAL '1 minute' FROM outgoing_webhook_health \
         WHERE webhook_id = $1",
    )
    .bind(&hook)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(since, "a new streak starts now");
    // Both.
    streak(19, "25 hours").await.unwrap();
    let body = next(20).await;
    assert_eq!(body["enabled"], false);
    assert_eq!(body["last_status"], "auto_disabled");
    let reason = body["disabled_reason"].as_str().expect("a reason");
    assert!(
        reason.starts_with("20 deliveries in a row have failed since 20")
            && reason.ends_with("Last error: HTTP 500"),
        "{reason}"
    );
    let (_, list) = call(&app, &tenant, "GET", "/outgoing-webhooks", None).await;
    assert_eq!(list[0]["disabled_reason"], reason);
    // Switched on again it starts afresh.
    let on = json!({"enabled": true});
    let (status, body) = call(&app, &tenant, "PUT", &path, Some(on)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["failure_count"], 0);
    assert_eq!(body["disabled_reason"], Value::Null);
    assert_eq!(next(1).await["enabled"], true);
}

/// Stopping stores what has happened and waits for the answers that are due.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_stops_leaves_everything_stored() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::from_millis(500)).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let first = service(&db);
    fire(&first, &tenant.org_id, "sent");
    receiver.wait_for(1, Duration::from_secs(10)).await;
    first.stop_sending();
    for n in 0..20 {
        fire(&first, &tenant.org_id, &format!("late{n}"));
    }
    first.finish().await;
    let rows = deliveries(db.pool(), &hook).await;
    let count = |status: &str| rows.iter().filter(|(_, now, _)| now == status).count();
    assert_eq!((count("success"), count("pending")), (1, 20), "{rows:?}");
    assert_eq!(receiver.got().len(), 1);

    let next = service(&db);
    next.start();
    let got = receiver.wait_for(21, Duration::from_secs(20)).await;
    assert_eq!(got.len(), 21);
}

/// A few receivers that never answer do not take every turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backlog_of_others_does_not_hold_up_a_new_delivery() {
    let db = TestDatabase::new().await;
    let slow = Receiver::start(200, Duration::from_secs(1)).await;
    let fast = Receiver::start(200, Duration::ZERO).await;
    // Four slots, one for each webhook, and four slow webhooks.
    let service = Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 5, 4));
    for _ in 0..4 {
        let tenant = seed_tenant(db.pool()).await;
        insert_hook(db.pool(), &tenant.org_id, &slow.url).await;
        for n in 0..15 {
            fire(&service, &tenant.org_id, &format!("j{n}"));
        }
    }
    slow.wait_for(4, Duration::from_secs(10)).await;
    let tenant = seed_tenant(db.pool()).await;
    insert_hook(db.pool(), &tenant.org_id, &fast.url).await;
    fire(&service, &tenant.org_id, "j");
    let got = fast.wait_for(1, Duration::from_secs(10)).await;
    assert_eq!(got.len(), 1, "waited for the deliveries of others");
    assert!(slow.got().len() < 60, "the others were not done yet");
}

/// A row that 0.1.133 writes, or delivers by hand, beside this version is not sent
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_rows_of_the_version_before_are_left_alone() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    // Its first attempt failed; the next one waits in its memory.
    sqlx::query(
        "INSERT INTO outgoing_webhook_deliveries (id, webhook_id, event, status, payload, \
            status_code, response_body, error, attempts, created_at, delivered_at) \
         VALUES ('old', $1, 'job.created', 'failed', '{}', 500, NULL, 'HTTP 500', 1, NOW(), NOW())",
    )
    .bind(&hook)
    .execute(db.pool())
    .await
    .unwrap();
    // It knows nothing of the plan of a row it delivers.
    sqlx::query(
        "INSERT INTO outgoing_webhook_deliveries (id, webhook_id, event, status, payload, \
            attempts, next_attempt_at) \
         VALUES ('by hand', $1, 'job.created', 'success', '{}', 2, NOW())",
    )
    .bind(&hook)
    .execute(db.pool())
    .await
    .unwrap();
    let service = service(&db);
    service.start();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(receiver.got().len(), 0);
}

/// Deliveries that nobody wants any more are closed, and say why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_deliveries_of_a_disabled_webhook_are_closed() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::ZERO).await;
    let hook = insert_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let first = service(&db);
    first.stop_sending();
    fire(&first, &tenant.org_id, "j1");
    first.finish().await;
    sqlx::query("UPDATE outgoing_webhooks SET enabled = FALSE")
        .execute(db.pool())
        .await
        .unwrap();
    let next = service(&db);
    next.start();
    settled(db.pool(), &hook, "failed", 0).await;
    assert_eq!(planned_in(db.pool(), &hook).await, None);
    let error: String = sqlx::query_scalar("SELECT error FROM outgoing_webhook_deliveries")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(
        error.starts_with("Not sent: the webhook was disabled"),
        "{error}"
    );
    assert_eq!(receiver.got().len(), 0);
}

/// Room for 4 events of requests and 1 of a sweep.
fn small_service(db: &TestDatabase) -> Arc<OutgoingWebhookService> {
    let limits = DeliveryLimits {
        max_concurrent: 8,
        queue_capacity: 4,
        per_webhook_concurrency: 8,
    };
    Arc::new(OutgoingWebhookService::with_limits(
        (*db.pool).clone(),
        5,
        limits,
    ))
}

const DEPENDENTS: usize = 50;

/// A job with this status in queue `first`, and 50 in queue `then` that wait for it.
async fn seed_dependents(pool: &sqlx::PgPool, org_id: &str, parent: &str, status: &str) {
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, payload, status) \
         VALUES ($1, $2, 'first', '{}', $3)",
    )
    .bind(parent)
    .bind(org_id)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "WITH waiting AS ( \
             INSERT INTO jobs (id, organization_id, queue_name, payload, status, dependencies_met) \
             SELECT $1 || '-' || n, $2, 'then', '{}', 'pending', FALSE \
             FROM generate_series(1, $3) n RETURNING id \
         ) \
         INSERT INTO job_dependencies (id, job_id, depends_on_job_id) \
         SELECT gen_random_uuid()::TEXT, id, $1 FROM waiting",
    )
    .bind(parent)
    .bind(org_id)
    .bind(DEPENDENTS as i32)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_cancelled_hook(pool: &sqlx::PgPool, org_id: &str, url: &str) -> String {
    let hook = insert_hook(pool, org_id, url).await;
    sqlx::query("UPDATE outgoing_webhooks SET events = ARRAY['job.cancelled'] WHERE id = $1")
        .bind(&hook)
        .execute(pool)
        .await
        .unwrap();
    hook
}

/// The jobs whose `job.cancelled` is stored for the webhook.
async fn cancelled_stored(pool: &sqlx::PgPool, hook: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(DISTINCT payload->'data'->>'job_id') FROM outgoing_webhook_deliveries \
         WHERE webhook_id = $1 AND event = 'job.cancelled'",
    )
    .bind(hook)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// They went into memory without a pause, and what found no place was dropped.
#[tokio::test]
async fn a_sweep_over_more_jobs_than_places_loses_no_event() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::ZERO).await;
    let hook = insert_cancelled_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    seed_dependents(db.pool(), &tenant.org_id, "dead", "deadletter").await;
    let webhooks = small_service(&db);
    let scheduler = Scheduler::new(
        Arc::clone(&db.pool),
        None,
        Arc::new(Metrics::new()),
        Arc::clone(&webhooks),
    );

    scheduler.update_job_dependencies().await.unwrap();
    webhooks.finish().await;
    assert_eq!(webhooks.deliveries_dropped(), 0);
    assert_eq!(cancelled_stored(db.pool(), &hook).await, DEPENDENTS as i64);

    // Jobs whose worker died at the last attempt, each with a webhook of its own.
    sqlx::query(
        "INSERT INTO jobs (id, organization_id, queue_name, payload, status, max_retries, \
                           lease_expires_at, started_at, completion_webhook) \
         SELECT 'lost-' || n, $1, 'q', '{}', 'processing', 0, NOW() - INTERVAL '1 second', \
                NOW(), $2 FROM generate_series(1, 50) n",
    )
    .bind(&tenant.org_id)
    .bind(&receiver.url)
    .execute(db.pool())
    .await
    .unwrap();
    scheduler.recover_expired_leases().await.unwrap();
    webhooks.finish().await;
    assert_eq!(webhooks.completions_dropped(), 0);
    assert_eq!(webhooks.deliveries_dropped(), 0);
}

#[tokio::test]
async fn deleting_a_job_that_many_wait_for_loses_no_event() {
    let db = TestDatabase::new().await;
    let tenant = seed_tenant(db.pool()).await;
    let receiver = Receiver::start(200, Duration::ZERO).await;
    let hook = insert_cancelled_hook(db.pool(), &tenant.org_id, &receiver.url).await;
    let webhooks = small_service(&db);
    let app = app_with(&db, &webhooks);

    seed_dependents(db.pool(), &tenant.org_id, "purged", "deadletter").await;
    let purge = json!({"confirm": true});
    let (status, body) = call(&app, &tenant, "POST", "/jobs/dlq/purge", Some(purge)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The end of the process waits for what still waits for a place.
    webhooks.finish().await;
    assert_eq!(webhooks.deliveries_dropped(), 0, "purge");
    assert_eq!(cancelled_stored(db.pool(), &hook).await, DEPENDENTS as i64);

    seed_dependents(db.pool(), &tenant.org_id, "queued", "failed").await;
    let (status, body) = call(
        &app,
        &tenant,
        "DELETE",
        "/queues/first?delete_jobs=true",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    webhooks.finish().await;
    assert_eq!(webhooks.deliveries_dropped(), 0, "queue deletion");
    assert_eq!(
        cancelled_stored(db.pool(), &hook).await,
        2 * DEPENDENTS as i64
    );

    // In batches, as the scheduler carries on with a large one.
    seed_dependents(db.pool(), &tenant.org_id, "batched", "failed").await;
    sqlx::query(
        "INSERT INTO pending_deletions (organization_id, queue_name, jobs_until, worked_at) \
         VALUES ($1, 'first', NOW(), NOW() - INTERVAL '1 hour')",
    )
    .bind(&tenant.org_id)
    .execute(db.pool())
    .await
    .unwrap();
    let announce = Announcer::new(None, Arc::clone(&webhooks));
    spooled_backend::deletions::finish_abandoned(db.pool(), &announce)
        .await
        .unwrap();
    webhooks.finish().await;
    assert_eq!(webhooks.deliveries_dropped(), 0, "batches");
    assert_eq!(
        cancelled_stored(db.pool(), &hook).await,
        3 * DEPENDENTS as i64
    );
}
