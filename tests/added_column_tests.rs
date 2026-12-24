//! A release may add a column to a table while servers of the version before it
//! keep running: no statement reads `*`, whose meaning changes under them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn source_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read a source folder") {
        let path = entry.expect("a folder entry").path();
        if path.is_dir() {
            source_files(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// `text` without `//` comments, in upper case, every run of white space one space.
fn normalized(text: &str) -> String {
    text.lines()
        .map(|line| match line.find("//") {
            // Not the `//` of a URL.
            Some(at) if !line[..at].ends_with(':') => &line[..at],
            _ => line,
        })
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
        .to_uppercase()
}

/// The places in `text` where a statement selects or returns every column.
fn reads_every_column(text: &str) -> Vec<String> {
    let text = normalized(text);
    let mut found = Vec::new();
    for keyword in ["SELECT ", "RETURNING "] {
        for (at, _) in text.match_indices(keyword) {
            // The list runs to FROM or to the end of the literal; `COUNT(*)` is
            // not a column list.
            let list = &text[at + keyword.len()..];
            let end = [" FROM ", "\"", ";"]
                .iter()
                .filter_map(|stop| list.find(stop))
                .min()
                .unwrap_or(list.len());
            let list = &list[..end];
            let star = list.split(',').any(|item| {
                let item = item.trim().trim_start_matches("DISTINCT ").trim();
                item == "*" || item.ends_with(".*")
            });
            if star {
                found.push(format!("{keyword}{list}"));
            }
        }
    }
    found
}

#[test]
fn the_scan_sees_every_spelling_of_a_star() {
    for sql in [
        "\"SELECT * FROM jobs WHERE id = $1\"",
        "r#\"\n   select *\n   from jobs\n\"#",
        "\"SELECT j.* FROM jobs j\"",
        "\"SELECT j.id, w.* FROM jobs j\"",
        "\"SELECT DISTINCT * FROM jobs\"",
        "\"UPDATE jobs SET a = 1 RETURNING *\"",
        "\"UPDATE jobs SET a = 1 RETURNING jobs.*\"",
        "qb.push(\"SELECT *\")",
    ] {
        assert_eq!(reads_every_column(sql).len(), 1, "{sql}");
    }
    for sql in [
        "\"SELECT COUNT(*) FROM jobs\"",
        "\"SELECT COUNT(*) FILTER (WHERE a) AS n, id FROM jobs\"",
        "\"SELECT EXTRACT(EPOCH FROM a) * 1000 FROM jobs\"",
        "\"SELECT id FROM jobs\" // not SELECT * FROM jobs",
    ] {
        assert!(reads_every_column(sql).is_empty(), "{sql}");
    }
}

#[test]
fn no_statement_reads_every_column() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    source_files(&src, &mut files);
    assert!(files.len() > 50, "the sources were not found");
    let mut offenders = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read a source file");
        for place in reads_every_column(&text) {
            offenders.push(format!("{}: {place}", file.display()));
        }
    }
    assert!(
        offenders.is_empty(),
        "name the columns (`columns!` in src/models/table_columns.rs), so that a later release \
         can add one while this version still runs:\n{}",
        offenders.join("\n")
    );
}

/// The arms of the `columns!` macro: table and columns.
fn column_lists() -> Vec<(String, BTreeSet<String>)> {
    let text = include_str!("../src/models/table_columns.rs");
    text.split("\n    (")
        .skip(1)
        .map(|arm| {
            let (table, rest) = arm.split_once(')').expect("a table name");
            let list = rest.split('"').nth(1).expect("a column list");
            // Commas inside parentheses separate arguments, not columns.
            let mut depth = 0;
            let columns = list
                .replace('\\', " ")
                .split(|c| {
                    depth += i32::from(c == '(') - i32::from(c == ')');
                    c == ',' && depth == 0
                })
                // `a AS b` is read as `b`.
                .map(|c| c.rsplit(" AS ").next().unwrap_or(c).trim().to_string())
                .collect();
            (table.to_string(), columns)
        })
        .collect()
}

#[test]
fn the_column_lists_are_those_of_the_models() {
    let models = [
        (
            "api_keys",
            "ApiKey",
            include_str!("../src/models/api_key.rs"),
        ),
        ("jobs", "Job", include_str!("../src/models/job.rs")),
        (
            "organizations",
            "Organization",
            include_str!("../src/models/organization.rs"),
        ),
        (
            "outgoing_webhook_deliveries",
            "OutgoingWebhookDelivery",
            include_str!("../src/models/webhook.rs"),
        ),
        (
            "outgoing_webhooks",
            "OutgoingWebhook",
            include_str!("../src/models/webhook.rs"),
        ),
        (
            "queue_config",
            "QueueConfig",
            include_str!("../src/models/queue_config.rs"),
        ),
        (
            "schedules",
            "Schedule",
            include_str!("../src/models/schedule.rs"),
        ),
        ("workers", "Worker", include_str!("../src/models/worker.rs")),
        (
            "workflows",
            "Workflow",
            include_str!("../src/models/workflow.rs"),
        ),
    ];
    let lists = column_lists();
    assert_eq!(
        lists
            .iter()
            .map(|(table, _)| table.as_str())
            .collect::<Vec<_>>(),
        models.iter().map(|(table, ..)| *table).collect::<Vec<_>>(),
    );
    for ((table, columns), (_, model, source)) in lists.into_iter().zip(models) {
        let body = source
            .split_once(&format!("pub struct {model} {{"))
            .and_then(|(_, rest)| rest.split_once("\n}"))
            .expect("the struct")
            .0;
        let fields: BTreeSet<String> = body
            .lines()
            .filter_map(|line| line.trim().strip_prefix("pub "))
            .filter_map(|field| field.split_once(':'))
            .map(|(name, _)| name.to_string())
            .collect();
        // A `#[sqlx(default)]` field that is missing from the list would read
        // as empty instead of failing.
        assert_eq!(columns, fields, "{table}");
    }
}

#[cfg(feature = "docker-tests")]
mod common;

#[cfg(feature = "docker-tests")]
mod running_server {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use axum::Router;
    use futures::StreamExt;
    use serde_json::{json, Value};
    use sqlx::postgres::PgPoolOptions;
    use sqlx::PgPool;
    use tower::ServiceExt;

    use spooled_backend::api::{router, AppState};
    use spooled_backend::config::{QueueSettings, Settings, WorkerSettings};
    use spooled_backend::db::Database;
    use spooled_backend::grpc::proto::queue_service_server::QueueService;
    use spooled_backend::grpc::proto::{DequeueRequest, GetJobRequest, StreamJobsRequest};
    use spooled_backend::grpc::services::QueueServiceImpl;
    use spooled_backend::observability::Metrics;
    use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;
    use spooled_backend::scheduler::Scheduler;

    use super::common::TestDatabase;

    const ADMIN: &str = "added-column-admin";

    struct Server {
        app: Router,
        grpc: QueueServiceImpl,
        scheduler: Scheduler,
        webhooks: Arc<OutgoingWebhookService>,
        org: String,
        key: String,
        failures: Vec<String>,
        calls: usize,
    }

    impl Server {
        /// One request that has to succeed; the answer's JSON.
        async fn call(&mut self, method: &str, uri: &str, body: Option<Value>) -> Value {
            let uri = format!("/api/v1{uri}");
            let mut req = Request::builder()
                .method(method)
                .uri(&uri)
                .header("Authorization", format!("Bearer {}", self.key))
                .header("X-Admin-Key", ADMIN);
            if body.is_some() {
                req = req.header("Content-Type", "application/json");
            }
            let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
            let res = self
                .app
                .clone()
                .oneshot(req.body(body).unwrap())
                .await
                .expect("request");
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
                .await
                .unwrap();
            self.calls += 1;
            if !status.is_success() {
                self.failures.push(format!(
                    "{method} {uri}: {status} {}",
                    String::from_utf8_lossy(&bytes)
                ));
            }
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        }

        async fn enqueue(&mut self, queue: &str) -> String {
            let job = self
                .call(
                    "POST",
                    "/jobs",
                    Some(json!({"queue_name": queue, "payload": {"job_type": "mail"}, "max_retries": 0})),
                )
                .await;
            job["id"].as_str().unwrap_or_default().to_string()
        }

        async fn claim(&mut self, queue: &str) -> (String, Value) {
            let claimed = self
                .call(
                    "POST",
                    "/jobs/claim",
                    Some(json!({"queue_name": queue, "worker_id": "worker-a", "limit": 1})),
                )
                .await;
            let job = &claimed["jobs"][0];
            (
                job["id"].as_str().unwrap_or("none").to_string(),
                json!({"worker_id": "worker-a", "lease_id": job["lease_id"]}),
            )
        }

        fn grpc_request<T>(&self, body: T) -> tonic::Request<T> {
            let mut request = tonic::Request::new(body);
            request
                .metadata_mut()
                .insert("x-api-key", self.key.parse().unwrap());
            request
        }

        fn note<T, E: std::fmt::Debug>(&mut self, what: &str, result: Result<T, E>) -> Option<T> {
            self.calls += 1;
            result
                .map_err(|e| self.failures.push(format!("{what}: {e:?}")))
                .ok()
        }

        /// Everything a running server does all day, once.
        async fn round(&mut self, n: usize) {
            // Jobs over REST.
            let id = self.enqueue("rest").await;
            self.call("GET", &format!("/jobs/{id}"), None).await;
            for list in ["/jobs", "/jobs?q=mail", "/jobs?q=re", "/jobs?job_type=mail"] {
                self.call("GET", list, None).await;
            }
            self.call(
                "POST",
                "/jobs/bulk",
                Some(json!({"queue_name": "bulk", "jobs": [{"payload": {}}, {"payload": {}}]})),
            )
            .await;
            let (id, mut lease) = self.claim("rest").await;
            self.call(
                "POST",
                &format!("/jobs/{id}/heartbeat"),
                Some(lease.clone()),
            )
            .await;
            self.call("POST", &format!("/jobs/{id}/complete"), Some(lease.clone()))
                .await;
            self.enqueue("rest").await;
            let (id, next) = self.claim("rest").await;
            lease = next;
            lease["error"] = json!("boom");
            self.call("POST", &format!("/jobs/{id}/fail"), Some(lease))
                .await;
            self.call("GET", "/jobs/dlq", None).await;
            self.call("POST", &format!("/jobs/{id}/retry"), None).await;
            self.call("GET", &format!("/jobs/{id}/history"), None).await;
            self.call(
                "PUT",
                &format!("/jobs/{id}/priority"),
                Some(json!({"priority": 5})),
            )
            .await;
            self.call("DELETE", &format!("/jobs/{id}"), None).await;
            self.call("GET", "/jobs/stats", None).await;
            self.call("GET", "/dashboard", None).await;

            // Queues, workers, keys, the organization.
            self.call(
                "PUT",
                "/queues/kept/config",
                Some(json!({"max_retries": 2})),
            )
            .await;
            for read in [
                "/queues",
                "/queues/kept",
                "/queues/kept/stats",
                "/workers",
                "/api-keys",
                "/organizations",
                "/organizations/usage",
                "/billing/status",
            ] {
                self.call("GET", read, None).await;
            }
            self.call("POST", "/queues/kept/pause", None).await;
            self.call("POST", "/queues/kept/resume", None).await;
            self.call(
                "POST",
                "/workers/register",
                Some(json!({"worker_id": "worker-a", "queue_name": "rest", "hostname": "host"})),
            )
            .await;
            self.call("GET", "/workers/worker-a", None).await;
            self.call(
                "POST",
                "/workers/worker-a/heartbeat",
                Some(json!({"current_jobs": 0})),
            )
            .await;
            let key = self
                .call(
                    "POST",
                    "/api-keys",
                    Some(json!({"name": format!("key {n}")})),
                )
                .await;
            let key = key["id"].as_str().unwrap_or("none").to_string();
            self.call("GET", &format!("/api-keys/{key}"), None).await;
            self.call(
                "PUT",
                &format!("/api-keys/{key}"),
                Some(json!({"name": "renamed"})),
            )
            .await;
            self.call("DELETE", &format!("/api-keys/{key}"), None).await;
            let org = self.org.clone();
            self.call("GET", &format!("/organizations/{org}"), None)
                .await;
            self.call("GET", &format!("/organizations/{org}/members"), None)
                .await;
            self.call(
                "PUT",
                &format!("/organizations/{org}"),
                Some(json!({"name": "Renamed"})),
            )
            .await;
            self.call("GET", "/organizations/webhook-token", None).await;
            let key = self.key.clone();
            self.call("POST", "/auth/login", Some(json!({"api_key": key})))
                .await;

            // Schedules, workflows, webhooks.
            let schedule = self
                .call(
                    "POST",
                    "/schedules",
                    Some(
                        json!({"name": format!("s{n}"), "cron_expression": "0 3 * * *",
                                "queue_name": "cron", "payload_template": {}}),
                    ),
                )
                .await;
            let schedule = schedule["id"].as_str().unwrap_or("none").to_string();
            self.call("GET", "/schedules", None).await;
            self.call("GET", &format!("/schedules/{schedule}"), None)
                .await;
            self.call(
                "PUT",
                &format!("/schedules/{schedule}"),
                Some(json!({"priority": 1})),
            )
            .await;
            for action in ["pause", "resume", "trigger"] {
                self.call("POST", &format!("/schedules/{schedule}/{action}"), None)
                    .await;
            }
            self.call("GET", &format!("/schedules/{schedule}/history"), None)
                .await;
            self.call("DELETE", &format!("/schedules/{schedule}"), None)
                .await;
            let flow = self
                .call(
                    "POST",
                    "/workflows",
                    Some(json!({"name": "flow", "jobs": [
                        {"key": "a", "queue_name": "flow", "payload": {}},
                        {"key": "b", "queue_name": "flow", "payload": {}, "depends_on": ["a"]}]})),
                )
                .await;
            let flow = flow["workflow_id"].as_str().unwrap_or("none").to_string();
            self.call("GET", "/workflows", None).await;
            self.call("GET", "/workflows?status=running", None).await;
            self.call("GET", &format!("/workflows/{flow}"), None).await;
            self.call("POST", &format!("/workflows/{flow}/cancel"), None)
                .await;
            let hook = self
                .call(
                    "POST",
                    "/outgoing-webhooks",
                    Some(json!({"name": "hook", "url": "https://example.com/hook",
                                "events": ["job.completed"], "enabled": false})),
                )
                .await;
            let hook = hook["id"].as_str().unwrap_or("none").to_string();
            self.call("GET", "/outgoing-webhooks", None).await;
            self.call("GET", &format!("/outgoing-webhooks/{hook}"), None)
                .await;
            self.call(
                "GET",
                &format!("/outgoing-webhooks/{hook}/deliveries"),
                None,
            )
            .await;
            self.call("DELETE", &format!("/outgoing-webhooks/{hook}"), None)
                .await;
            let webhooks = Arc::clone(&self.webhooks);
            let sent = webhooks
                .dispatch_event("job.created".into(), "id", json!({}), &org)
                .await;
            self.note("dispatch_event", sent);

            // The operator's side.
            for list in [
                "",
                "?plan_tier=enterprise",
                "?search=added",
                "?plan_tier=enterprise&search=a",
            ] {
                self.call("GET", &format!("/admin/organizations{list}"), None)
                    .await;
            }
            self.call("GET", &format!("/admin/organizations/{org}"), None)
                .await;
            self.call(
                "PATCH",
                &format!("/admin/organizations/{org}"),
                Some(json!({"plan_tier": "enterprise"})),
            )
            .await;

            // Jobs over gRPC, and the sweeps.
            for queue in ["unary", "stream"] {
                self.enqueue(queue).await;
            }
            let dequeue = self.grpc_request(DequeueRequest {
                queue_name: "unary".into(),
                worker_id: "worker-a".into(),
                lease_duration_secs: 60,
                batch_size: 1,
            });
            let dequeued = self.grpc.dequeue(dequeue).await;
            if let Some(jobs) = self.note("gRPC Dequeue", dequeued) {
                let jobs = jobs.into_inner().jobs;
                assert_eq!(jobs.len(), 1, "the gRPC claim of round {n}");
                let get = self.grpc_request(GetJobRequest {
                    job_id: jobs[0].id.clone(),
                });
                let got = self.grpc.get_job(get).await;
                self.note("gRPC GetJob", got);
            }
            let stream = self.grpc_request(StreamJobsRequest {
                queue_name: "stream".into(),
                worker_id: "worker-a".into(),
                lease_duration_secs: 60,
            });
            let opened = self.grpc.stream_jobs(stream).await;
            if let Some(stream) = self.note("gRPC StreamJobs", opened) {
                let first =
                    tokio::time::timeout(Duration::from_secs(60), stream.into_inner().next())
                        .await
                        .expect("the stream sends the waiting job")
                        .expect("an item");
                self.note("gRPC StreamJobs item", first);
            }
            let swept = self.scheduler.recover_expired_leases().await;
            self.note("recover_expired_leases", swept);
            let swept = self.scheduler.update_job_dependencies().await;
            self.note("update_job_dependencies", swept);
            let swept = self.scheduler.process_cron_schedules().await;
            self.note("process_cron_schedules", swept);
            let swept = self.scheduler.cleanup_stale_workers().await;
            self.note("cleanup_stale_workers", swept);
        }
    }

    async fn server(pool: Arc<PgPool>) -> Server {
        let org = uuid::Uuid::new_v4().to_string();
        let limits =
            json!({"rate_limit_requests_per_second": 100_000, "rate_limit_burst": 100_000});
        sqlx::query(
            "INSERT INTO organizations (id, name, slug, plan_tier, custom_limits, settings) \
             VALUES ($1, 'Added', 'added', 'enterprise', $2, '{\"webhook_token\": \"token\"}')",
        )
        .bind(&org)
        .bind(limits)
        .execute(&*pool)
        .await
        .unwrap();
        let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues) \
             VALUES ('key', $1, $2, $3, $4, 'key', '{*}')",
        )
        .bind(&org)
        .bind(bcrypt::hash(&key, 4).unwrap())
        .bind(key.chars().take(8).collect::<String>())
        .bind(spooled_backend::models::api_key_lookup_hash(&key))
        .execute(&*pool)
        .await
        .unwrap();

        let mut settings = Settings::load_for_testing();
        settings.registration.admin_api_key = Some(ADMIN.to_string());
        let webhooks = Arc::new(OutgoingWebhookService::new((*pool).clone(), 1, 4));
        Server {
            app: router(AppState::new(
                Database::from_pool(Arc::clone(&pool)),
                None,
                Metrics::new(),
                settings,
            )),
            grpc: QueueServiceImpl::new(
                Arc::clone(&pool),
                Arc::new(Metrics::new()),
                None,
                Arc::clone(&webhooks),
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
                    fallback_poll_interval_secs: 5,
                },
            ),
            scheduler: Scheduler::new(
                Arc::clone(&pool),
                None,
                Arc::new(Metrics::new()),
                Arc::clone(&webhooks),
            ),
            webhooks,
            org,
            key,
            failures: Vec::new(),
            calls: 0,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_server_survives_a_new_column_in_every_table() {
        let db = TestDatabase::new().await;
        // Few connections, each with every statement in its cache after some rounds.
        let pool = Arc::new(
            PgPoolOptions::new()
                .min_connections(3)
                .max_connections(3)
                .acquire_timeout(Duration::from_secs(60))
                .connect_with((*db.pool.connect_options()).clone())
                .await
                .unwrap(),
        );
        let mut server = server(Arc::clone(&pool)).await;
        for n in 0..4 {
            server.round(n).await;
        }
        assert_eq!(
            server.failures,
            Vec::<String>::new(),
            "before the new columns"
        );
        let calls = server.calls;

        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT c.relname::TEXT FROM pg_class c \
             WHERE c.relnamespace = 'public'::regnamespace AND c.relkind IN ('r', 'p') \
               AND NOT c.relispartition AND c.relname <> '_sqlx_migrations' ORDER BY 1",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        for table in ["jobs", "organizations", "workers", "queue_config"] {
            assert!(
                tables.iter().any(|t| t == table),
                "{table} is not in {tables:?}"
            );
        }
        for table in &tables {
            // As a later release would: nullable, and with a default.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE \"{table}\" ADD COLUMN added_later TEXT, \
                 ADD COLUMN added_with_default INTEGER NOT NULL DEFAULT 7"
            )))
            .execute(db.pool())
            .await
            .expect(table);
        }

        for n in 4..8 {
            server.round(n).await;
        }
        assert!(
            server.failures.is_empty(),
            "{} of {calls} calls failed after the new columns:\n{}",
            server.failures.len(),
            server.failures.join("\n")
        );
        assert_eq!(server.calls, 2 * calls, "both halves made the same calls");
    }
}
