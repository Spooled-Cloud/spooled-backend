#![cfg(feature = "docker-tests")]
//! Mails that tell somebody what happened to their organization, and the one bcrypt
//! check that requests with the same key share.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use spooled_backend::api::middleware::bcrypt_gate::test_hooks;
use spooled_backend::api::{router, AppState};
use spooled_backend::config::{EmailProvider, Settings};
use spooled_backend::db::Database;
use spooled_backend::observability::Metrics;
use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;

use common::TestDatabase;

const ADMIN: &str = "notices-admin-key";
const WEBHOOK_TOKEN: &str = "whk_notices";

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

fn app_with(db: &TestDatabase, settings: Settings) -> Router {
    router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        None,
        Metrics::new(),
        settings,
    ))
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

/// A mail provider that takes every mail with `status`.
async fn provider(status: u16) -> (MockServer, Settings) {
    let provider = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(status))
        .mount(&provider)
        .await;
    let mut settings = Settings::load_for_testing();
    settings.registration.admin_api_key = Some(ADMIN.to_string());
    settings.email.provider = EmailProvider::Resend;
    settings.email.api_key = Some("re_test".to_string());
    settings.email.api_url = Some(format!("{}/emails", provider.uri()));
    (provider, settings)
}

/// The mails that arrived, after a wait for `at_least` of them.
async fn mails(provider: &MockServer, at_least: usize) -> Vec<Value> {
    for _ in 0..50 {
        if provider.received_requests().await.unwrap().len() >= at_least.max(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // One too many would come now.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let requests = provider.received_requests().await.unwrap();
    requests
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

async fn login_address(pool: &PgPool, org: &str, address: &str, verified: bool) {
    sqlx::query(
        "UPDATE organizations SET billing_email = $2, \
             billing_email_verified_at = CASE WHEN $3 THEN NOW() END WHERE id = $1",
    )
    .bind(org)
    .bind(address)
    .bind(verified)
    .execute(pool)
    .await
    .unwrap();
}

async fn admin_sets_address(app: &Router, org: &str, address: &str) {
    let uri = format!("/api/v1/admin/organizations/{org}");
    let body = json!({ "billing_email": address });
    let (status, _, body) = send(app, "PATCH", &uri, &[("X-Admin-Key", ADMIN)], Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_old_address_hears_that_the_login_address_changed() {
    let db = TestDatabase::new().await;
    let (provider, settings) = provider(200).await;
    let app = app_with(&db, settings);
    let t = tenant(db.pool(), json!({})).await;

    // Not a login address yet, and the same address once more: nobody is told.
    login_address(db.pool(), &t.org, "first@example.com", false).await;
    admin_sets_address(&app, &t.org, "second@example.com").await;
    admin_sets_address(&app, &t.org, "Second@example.com").await;
    assert_eq!(mails(&provider, 0).await, Vec::<Value>::new());

    // By an operator.
    admin_sets_address(&app, &t.org, "third@example.com").await;
    let sent = mails(&provider, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["to"], json!(["second@example.com"]));
    let text = sent[0]["text"].as_str().unwrap();
    assert!(text.contains("changed to t***d@example.com"), "{text}");
    assert!(!text.contains("third@"), "{text}");

    // By the organization itself, with the code for the new address.
    sqlx::query(
        "UPDATE organizations SET pending_billing_email = 'fourth@example.com' WHERE id = $1",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO email_login_codes (email, code, organization_id, expires_at) \
         VALUES ('fourth@example.com', 'verify:123456', $1, NOW() + INTERVAL '10 minutes')",
    )
    .bind(&t.org)
    .execute(db.pool())
    .await
    .unwrap();
    let uri = "/organizations/billing-email/verify";
    let (status, _, body) = call(&app, "POST", uri, &t.key, Some(json!({"code": "123456"}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = mails(&provider, 2).await;
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1]["to"], json!(["third@example.com"]));
}

#[tokio::test]
async fn a_mail_that_cannot_be_sent_does_not_stop_the_change() {
    let db = TestDatabase::new().await;
    let (provider, settings) = provider(500).await;
    let app = app_with(&db, settings);
    let t = tenant(db.pool(), json!({})).await;
    login_address(db.pool(), &t.org, "old@example.com", true).await;
    admin_sets_address(&app, &t.org, "new@example.com").await;
    assert_eq!(mails(&provider, 1).await.len(), 1);
}

/// A webhook of `org` with 19 failures since yesterday, which fails twice more.
async fn fail_to_deliver(db: &TestDatabase, settings: &Settings, org: &str) -> String {
    let receiver = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .mount(&receiver)
        .await;
    let hook = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "WITH hook AS (INSERT INTO outgoing_webhooks \
             (id, organization_id, name, url, events, enabled, failure_count) \
             VALUES ($1, $2, 'orders <b>', $3, ARRAY['job.created'], TRUE, 19)) \
         INSERT INTO outgoing_webhook_health (webhook_id, failing_since) \
         VALUES ($1, NOW() - INTERVAL '25 hours')",
    )
    .bind(&hook)
    .bind(org)
    .bind(format!("{}/secret-path", receiver.uri()))
    .execute(db.pool())
    .await
    .unwrap();
    let service = Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 1, 4));
    service.send_notices_with(settings.email.clone());
    for n in 0..2 {
        service.spawn_dispatch(
            org.to_string(),
            "job.created".to_string(),
            format!("job-{n}"),
            json!({}),
        );
    }
    for _ in 0..200 {
        let on: bool = sqlx::query_scalar("SELECT enabled FROM outgoing_webhooks WHERE id = $1")
            .bind(&hook)
            .fetch_one(db.pool())
            .await
            .unwrap();
        if !on {
            return hook;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the webhook was not switched off");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_organization_hears_once_that_its_webhook_was_switched_off() {
    let db = TestDatabase::new().await;
    let (provider, settings) = provider(200).await;
    let t = tenant(db.pool(), json!({})).await;
    login_address(db.pool(), &t.org, "owner@example.com", true).await;
    fail_to_deliver(&db, &settings, &t.org).await;
    let sent = mails(&provider, 1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["to"], json!(["owner@example.com"]));
    let (text, html) = (
        sent[0]["text"].as_str().unwrap(),
        sent[0]["html"].as_str().unwrap(),
    );
    assert!(text.contains("\"orders <b>\" was switched off"), "{text}");
    assert!(html.contains("orders &lt;b&gt;"), "{html}");
    // The address of a webhook can hold a secret.
    assert!(!text.contains("secret-path") && !html.contains("secret-path"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_hears_of_a_webhook_without_an_address_or_a_provider() {
    let db = TestDatabase::new().await;
    let (provider, mut settings) = provider(200).await;
    let t = tenant(db.pool(), json!({})).await;
    login_address(db.pool(), &t.org, "unconfirmed@example.com", false).await;
    fail_to_deliver(&db, &settings, &t.org).await;
    login_address(db.pool(), &t.org, "owner@example.com", true).await;
    settings.email.provider = EmailProvider::Console;
    fail_to_deliver(&db, &settings, &t.org).await;
    assert_eq!(mails(&provider, 0).await, Vec::<Value>::new());
}

/// Without Redis every request is a cache miss, as all are at the moment the cache
/// entry of a key ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_with_the_same_key_share_one_check() {
    let db = TestDatabase::new().await;
    let app = app_with(&db, Settings::load_for_testing());
    let t = tenant(db.pool(), json!({})).await;
    // The cost of a real key: a check takes long enough for all to arrive.
    sqlx::query("UPDATE api_keys SET key_hash = $2 WHERE organization_id = $1")
        .bind(&t.org)
        .bind(bcrypt::hash(&t.key, 12).unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    let before = test_hooks::verifies();
    let answers = futures::future::join_all((0..20).map(|_| {
        let (app, key) = (app.clone(), t.key.clone());
        tokio::spawn(async move { call(&app, "GET", "/queues", &key, None).await.0 })
    }))
    .await;
    assert!(answers.into_iter().all(|s| s.unwrap() == StatusCode::OK));
    let checks = test_hooks::verifies() - before;
    assert!(checks <= 3, "{checks} checks for one key");

    // Another key is checked for itself, and one that was switched off gets nothing
    // from a check that others share.
    let wrong = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    let (right, off) = tokio::join!(
        call(&app, "GET", "/queues", &t.key, None),
        call(&app, "GET", "/queues", &wrong, None)
    );
    assert_eq!((right.0, off.0), (StatusCode::OK, StatusCode::UNAUTHORIZED));
    sqlx::query("UPDATE api_keys SET is_active = FALSE WHERE organization_id = $1")
        .bind(&t.org)
        .execute(db.pool())
        .await
        .unwrap();
    let (status, _, _) = call(&app, "GET", "/queues", &t.key, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
