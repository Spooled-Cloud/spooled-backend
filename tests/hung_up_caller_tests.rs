#![cfg(feature = "docker-tests")]
//! A caller that hangs up in the middle of a request: the daily quota stays in step
//! with the jobs that exist, and every change is announced once.

mod common;

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;

use spooled_backend::api::{router, AppState};
use spooled_backend::config::{QueueSettings, Settings, WorkerSettings};
use spooled_backend::db::Database;
use spooled_backend::grpc::proto::queue_service_server::QueueService;
use spooled_backend::grpc::proto::EnqueueRequest;
use spooled_backend::grpc::services::QueueServiceImpl;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;

use common::TestDatabase;

const PATIENCE: Duration = Duration::from_secs(60);
const DAILY: &str = "SELECT COALESCE(SUM(jobs_created_today), 0)::BIGINT \
                     FROM organization_usage WHERE organization_id = $1";
const JOBS: &str = "SELECT COUNT(*) FROM jobs WHERE organization_id = $1";

struct Setup {
    db: TestDatabase,
    app: Router,
    webhooks: Arc<OutgoingWebhookService>,
    org: String,
    key: String,
}

impl Setup {
    async fn new() -> Self {
        let db = TestDatabase::new().await;
        let org = uuid::Uuid::new_v4().to_string();
        let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO organizations (id, name, slug, plan_tier, settings) \
             VALUES ($1, 'Hung up', 'hung-up', 'starter', '{\"webhook_token\": \"token\"}')",
        )
        .bind(&org)
        .execute(db.pool())
        .await
        .expect("seed org");
        sqlx::query(
            "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues) \
             VALUES ($1, $2, $3, $4, $5, 'hung-up', ARRAY[]::TEXT[])",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&org)
        .bind(bcrypt::hash(&key, 4).expect("hash key"))
        .bind(key.chars().take(8).collect::<String>())
        .bind(spooled_backend::models::api_key_lookup_hash(&key))
        .execute(db.pool())
        .await
        .expect("seed key");
        sqlx::query(
            "INSERT INTO outgoing_webhooks (organization_id, name, url, events) \
             VALUES ($1, 'hook', 'http://127.0.0.1:9/', \
                     ARRAY['job.created', 'job.retried', 'job.cancelled'])",
        )
        .bind(&org)
        .execute(db.pool())
        .await
        .expect("seed webhook");

        let webhooks = Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 4));
        let mut state = AppState::new(
            Database::from_pool(Arc::clone(&db.pool)),
            None,
            Metrics::new(),
            Settings::load_for_testing(),
        );
        state.outgoing_webhooks = Arc::clone(&webhooks);
        Self {
            app: router(state),
            db,
            webhooks,
            org,
            key,
        }
    }

    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// A request, as a future that owns all it needs.
    fn send(
        &self,
        verb: &str,
        path: &str,
        body: Value,
    ) -> impl Future<Output = (StatusCode, Value)> + Send + 'static {
        let request = Request::builder()
            .method(verb)
            .uri(format!("/api/v1{path}"))
            .header("Authorization", format!("Bearer {}", self.key))
            .header("X-Webhook-Token", "token")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = self.app.clone();
        async move {
            let response = app.oneshot(request).await.expect("an answer");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            )
        }
    }

    async fn ok(&self, verb: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.send(verb, path, body).await;
        assert!(status.is_success(), "{verb} {path}: {status} {answer}");
        answer
    }

    async fn job(&self, body: Value) -> String {
        let job = self.ok("POST", "/jobs", body).await;
        job["id"].as_str().unwrap().to_string()
    }

    /// Claim the only ready job of a queue and fail it. It has no retry left.
    async fn dead_letter(&self, queue: &str) {
        let claim = json!({"queue_name": queue, "worker_id": "w", "limit": 1});
        let claimed = self.ok("POST", "/jobs/claim", claim).await;
        let job = &claimed["jobs"][0];
        let path = format!("/jobs/{}/fail", job["id"].as_str().expect("a job to claim"));
        let failed = json!({"worker_id": "w", "lease_id": job["lease_id"], "error": "no"});
        self.ok("POST", &path, failed).await;
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .bind(&self.org)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    /// How often the webhook was told of `event`.
    async fn told(&self, event: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM outgoing_webhook_deliveries WHERE event = $1")
            .bind(event)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    /// The webhook hears of `event` until it was told `times`, and not once more.
    async fn told_exactly(&self, event: &str, times: i64, what: &str) {
        let deadline = Instant::now() + PATIENCE;
        while self.told(event).await < times && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.webhooks.finish().await;
        assert_eq!(self.told(event).await, times, "{what}: {event}");
    }

    /// Drop `request` while it waits for the lock that `lock` takes, and only then
    /// give the lock back.
    async fn hang_up<F>(&self, lock: &'static str, request: F, what: &str)
    where
        F: Future + Send + 'static,
        F::Output: std::fmt::Debug + Send + 'static,
    {
        let mut held = self.pool().begin().await.unwrap();
        sqlx::query(lock).execute(&mut *held).await.unwrap();
        let request = tokio::spawn(request);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(self.pool())
            .await
            .unwrap();
            if waiting > 0 {
                break;
            }
            if request.is_finished() {
                panic!("{what} did not wait: {:?}", request.await);
            }
            assert!(Instant::now() < deadline, "{what} never waited");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled(), "{what}");
        held.rollback().await.unwrap();
    }
}

fn grpc_enqueue(setup: &Setup) -> impl Future<Output = bool> + Send + 'static {
    let service = QueueServiceImpl::new(
        Arc::clone(&setup.db.pool),
        Arc::new(Metrics::new()),
        None,
        Arc::clone(&setup.webhooks),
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
    );
    let mut request = tonic::Request::new(EnqueueRequest {
        queue_name: "q".to_string(),
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert("x-api-key", setup.key.parse().unwrap());
    async move { service.enqueue(request).await.is_ok() }
}

/// The quota is reserved before the job is stored. A request that was dropped in
/// between left the reservation behind, and whoever tried again paid once more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_enqueue_whose_caller_hung_up_keeps_quota_and_jobs_in_step() {
    let setup = Setup::new().await;
    let schedule = json!({"name": "s", "cron_expression": "0 0 1 1 *", "queue_name": "q", "payload_template": {}});
    let schedule = setup.ok("POST", "/schedules", schedule).await;
    let trigger = format!("/schedules/{}/trigger", schedule["id"].as_str().unwrap());
    let event = format!("/webhooks/{}/custom", setup.org);
    let step = |key: &str| json!({"key": key, "queue_name": "q", "payload": {}});
    let requests = [
        ("/jobs", json!({"queue_name": "q", "payload": {}}), 1),
        (
            "/jobs/bulk",
            json!({"queue_name": "q", "jobs": [{"payload": {}}, {"payload": {}}, {"payload": {}}]}),
            3,
        ),
        (
            "/workflows",
            json!({"name": "w", "jobs": [step("a"), step("b")]}),
            2,
        ),
        (&trigger, json!({}), 1),
        (&event, json!({"queue_name": "q", "payload": {}}), 1),
    ];

    // A table that may only be read: the check before the insert passes.
    let lock = "LOCK TABLE jobs IN SHARE MODE";
    let mut expected = 0;
    for (path, body, jobs) in requests {
        setup
            .hang_up(lock, setup.send("POST", path, body), path)
            .await;
        expected += jobs;
        setup.told_exactly("job.created", expected, path).await;
        assert_eq!(setup.count(JOBS).await, expected, "{path}: jobs");
        assert_eq!(setup.count(DAILY).await, expected, "{path}: daily quota");
    }
    setup
        .hang_up(lock, grpc_enqueue(&setup), "gRPC Enqueue")
        .await;
    expected += 1;
    setup
        .told_exactly("job.created", expected, "gRPC Enqueue")
        .await;
    assert_eq!(setup.count(JOBS).await, expected, "gRPC: jobs");
    assert_eq!(setup.count(DAILY).await, expected, "gRPC: daily quota");
}

/// A child is stored before its dependency. A caller that hung up between the two
/// left a job nobody heard of, and its repeated call was told that the job exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_job_whose_caller_hung_up_is_announced_once() {
    let setup = Setup::new().await;
    let parent = setup.job(json!({"queue_name": "q", "payload": {}})).await;
    let child = json!({
        "queue_name": "q", "payload": {}, "parent_job_id": parent, "idempotency_key": "child"
    });
    let request = setup.send("POST", "/jobs", child.clone());
    setup
        .hang_up(
            "LOCK TABLE job_dependencies IN SHARE MODE",
            request,
            "child",
        )
        .await;
    setup.told_exactly("job.created", 2, "child").await;

    let again = setup.ok("POST", "/jobs", child).await;
    assert_eq!(again["created"], json!(false));
    setup.told_exactly("job.created", 2, "repeated call").await;
    let edges = "SELECT COUNT(*) FROM job_dependencies d JOIN jobs j ON j.id = d.job_id \
                 WHERE j.organization_id = $1";
    assert_eq!(setup.count(edges).await, 1);
    assert_eq!(setup.count(DAILY).await, 2);
}

/// The caller hangs up while the server waits for its COMMIT, which then succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_or_cancel_whose_caller_hung_up_is_announced_once() {
    let setup = Setup::new().await;
    let job = |queue: &str| json!({"queue_name": queue, "payload": {}, "max_retries": 0});
    let flow = |queue: &str| {
        let step = json!({"key": "a", "queue_name": queue, "payload": {}, "max_retries": 0});
        json!({"name": queue, "jobs": [step]})
    };

    let single = setup.job(job("single")).await;
    setup.dead_letter("single").await;
    setup.job(job("letters")).await;
    setup.dead_letter("letters").await;
    let parent = setup.job(job("purged")).await;
    let mut child = job("purged");
    child["parent_job_id"] = json!(parent);
    setup.job(child).await;
    setup.dead_letter("purged").await;
    let failed = setup.ok("POST", "/workflows", flow("failed")).await;
    setup.dead_letter("failed").await;
    let waiting = setup.ok("POST", "/workflows", flow("waiting")).await;
    let workflow = |made: &Value, verb: &str| {
        format!(
            "/workflows/{}/{verb}",
            made["workflow_id"].as_str().unwrap()
        )
    };

    // Runs at the COMMIT of every transaction that changes a job.
    sqlx::raw_sql(
        "CREATE FUNCTION wait_at_commit() RETURNS TRIGGER LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_advisory_xact_lock_shared(4711); RETURN NULL; END $$; \
         CREATE CONSTRAINT TRIGGER wait_at_commit AFTER UPDATE OR DELETE ON jobs \
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait_at_commit()",
    )
    .execute(setup.pool())
    .await
    .unwrap();
    let requests = [
        (format!("/jobs/{single}/retry"), json!({}), "job.retried", 1),
        (
            "/jobs/dlq/retry".to_string(),
            json!({"queue_name": "letters"}),
            "job.retried",
            2,
        ),
        (workflow(&failed, "retry"), json!({}), "job.retried", 3),
        (
            "/jobs/dlq/purge".to_string(),
            json!({"queue_name": "purged", "confirm": true}),
            "job.cancelled",
            1,
        ),
        (workflow(&waiting, "cancel"), json!({}), "job.cancelled", 2),
    ];
    for (path, body, event, times) in requests {
        let request = setup.send("POST", &path, body);
        setup
            .hang_up("SELECT pg_advisory_xact_lock(4711)", request, &path)
            .await;
        setup.told_exactly(event, times, &path).await;
    }
}
