#![cfg(feature = "docker-tests")]
//! Billing state, organizations and the admin routes: what a customer or an
//! operator relies on when events, requests and changes meet in any order.
//! Stripe is only ever a local mock server.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use spooled_backend::api::handlers::billing::with_stripe_api_base;
use spooled_backend::api::{router, AppState};
use spooled_backend::config::Settings;
use spooled_backend::db::Database;
use spooled_backend::observability::Metrics;

use common::{TestDatabase, TestRedis};

const ADMIN: &str = "billing-admin-state-test-key";
const WEBHOOK_SECRET: &str = "whsec_billing_admin_state";
const STARTER: &str = "price_state_starter";
const PRO: &str = "price_state_pro";
/// Half an hour ago, so that events of customers without an organization are
/// repeated.
fn a_while_ago() -> i64 {
    chrono::Utc::now().timestamp() - 1800
}

fn settings() -> Settings {
    let mut settings = Settings::load_for_testing();
    settings.registration.admin_api_key = Some(ADMIN.to_string());
    settings.stripe.secret_key = Some("sk_test_billing_admin_state".to_string());
    settings.stripe.webhook_secret = Some(WEBHOOK_SECRET.to_string());
    settings.stripe.starter_price_id = Some(STARTER.to_string());
    settings.stripe.pro_price_id = Some(PRO.to_string());
    settings
}

fn app(db: &TestDatabase) -> Router {
    router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        None,
        Metrics::new(),
        settings(),
    ))
}

struct Tenant {
    org_id: String,
    key: String,
}

async fn seed_tenant(pool: &sqlx::PgPool, plan: &str) -> Tenant {
    let org_id = uuid::Uuid::new_v4().to_string();
    let slug = format!("st-{}", &org_id[..8]);
    let email = format!("{slug}@example.com");
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at, settings) \
         VALUES ($1, $2, $2, $3, $4, NOW(), '{\"webhook_token\": \"whk_seeded\"}'::JSONB)",
    )
    .bind(&org_id)
    .bind(&slug)
    .bind(plan)
    .bind(&email)
    .execute(pool)
    .await
    .expect("seed org");
    let key = seed_key(pool, &org_id, &[]).await;
    Tenant { org_id, key }
}

async fn seed_key(pool: &sqlx::PgPool, org_id: &str, queues: &[&str]) -> String {
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues, is_active, created_at) \
         VALUES ($1, $2, $3, $4, $5, 'st', $6, TRUE, NOW())",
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

async fn on_subscription(pool: &sqlx::PgPool, org_id: &str, customer: &str, sub: &str, at: i64) {
    sqlx::query(
        "UPDATE organizations SET stripe_customer_id = $2, stripe_subscription_id = $3, \
         stripe_subscription_status = 'active', stripe_cancel_at_period_end = FALSE, \
         stripe_last_event_at = to_timestamp($4::BIGINT) WHERE id = $1",
    )
    .bind(org_id)
    .bind(customer)
    .bind(sub)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

async fn call(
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
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
    (status, json)
}

async fn as_admin(
    app: &Router,
    stripe: &MockServer,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let uri = format!("/api/v1/admin/organizations{uri}");
    with_stripe_api_base(
        stripe.uri(),
        call(app, method, &uri, &[("X-Admin-Key", ADMIN)], body),
    )
    .await
}

async fn as_tenant(
    app: &Router,
    key: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let bearer = format!("Bearer {key}");
    let uri = format!("/api/v1{uri}");
    call(app, method, &uri, &[("Authorization", &bearer)], body).await
}

async fn deliver(
    app: &Router,
    stripe: &MockServer,
    event_type: &str,
    created: i64,
    object: Value,
) -> (StatusCode, Value) {
    use hmac::{Hmac, KeyInit, Mac};
    let event = json!({
        "id": format!("evt_{}", uuid::Uuid::new_v4().simple()),
        "type": event_type,
        "created": created,
        "data": { "object": object }
    });
    let ts = chrono::Utc::now().timestamp();
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(format!("{ts}.{event}").as_bytes());
    let signature = format!("t={ts},v1={}", hex::encode(mac.finalize().into_bytes()));
    with_stripe_api_base(
        stripe.uri(),
        call(
            app,
            "POST",
            "/api/v1/billing/webhook",
            &[("Stripe-Signature", &signature)],
            Some(event),
        ),
    )
    .await
}

fn subscription(id: &str, customer: &str, price: &str, status: &str, created: i64) -> Value {
    json!({
        "id": id,
        "customer": customer,
        "status": status,
        "created": created,
        "cancel_at_period_end": false,
        "items": { "data": [{ "price": { "id": price } }] }
    })
}

fn paid_checkout(session: &str, org_id: &str, customer: &str, sub: &str) -> Value {
    json!({
        "id": session,
        "customer": customer,
        "subscription": sub,
        "payment_status": "paid",
        "metadata": { "spooled_org_id": org_id }
    })
}

/// Let the mock know a subscription: GET answers `object`, DELETE ends it.
async fn stripe_has(stripe: &MockServer, object: &Value) {
    let route = format!("/v1/subscriptions/{}", object["id"].as_str().unwrap());
    Mock::given(method("GET"))
        .and(path(route.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(object))
        .mount(stripe)
        .await;
    Mock::given(method("DELETE"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "canceled"})))
        .mount(stripe)
        .await;
}

async fn stripe_sells(stripe: &MockServer, session: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/checkout/sessions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": session,
            "url": format!("https://checkout.example/{session}")
        })))
        .up_to_n_times(1)
        .mount(stripe)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/checkout/sessions/{session}/expire")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "expired"})))
        .mount(stripe)
        .await;
}

async fn requests(stripe: &MockServer, verb: &str, route: &str) -> usize {
    stripe
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == verb && r.url.path() == route)
        .count()
}

/// plan | subscription | status
async fn billing(pool: &sqlx::PgPool, org_id: &str) -> String {
    sqlx::query_scalar(
        "SELECT concat_ws('|', plan_tier, COALESCE(stripe_subscription_id, '-'), \
         COALESCE(stripe_subscription_status, '-')) FROM organizations WHERE id = $1",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

// ---------------------------------------------------------------------------
// Checkouts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_checkout_paid_after_the_delete_does_not_go_on_charging() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    for (how, query) in [("hard", "?hard_delete=true"), ("soft", "")] {
        let org = seed_tenant(db.pool(), "free").await;
        let (session, sub) = (format!("cs_{how}"), format!("sub_{how}"));
        let customer = format!("cus_{how}");
        stripe_sells(&stripe, &session).await;
        stripe_has(&stripe, &subscription(&sub, &customer, PRO, "active", t)).await;
        let (status, body) = with_stripe_api_base(
            stripe.uri(),
            as_tenant(
                &app,
                &org.key,
                "POST",
                "/billing/checkout",
                Some(json!({"plan": "pro"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let uri = format!("/{}{query}", org.org_id);
        let (status, body) = as_admin(&app, &stripe, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let expire = format!("/v1/checkout/sessions/{session}/expire");
        assert_eq!(
            requests(&stripe, "POST", &expire).await,
            1,
            "{how}: the page stays payable"
        );

        let paid = paid_checkout(&session, &org.org_id, &customer, &sub);
        let (status, body) = deliver(&app, &stripe, "checkout.session.completed", t, paid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let route = format!("/v1/subscriptions/{sub}");
        assert_eq!(
            requests(&stripe, "DELETE", &route).await,
            1,
            "{how}: the subscription of a deleted organization goes on charging"
        );
    }
}

#[tokio::test]
async fn a_checkout_of_another_install_is_left_alone() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    stripe_has(
        &stripe,
        &subscription("sub_far", "cus_far", PRO, "active", t),
    )
    .await;
    let paid = paid_checkout("cs_far", "an-org-of-another-install", "cus_far", "sub_far");
    let (status, body) = deliver(&app, &stripe, "checkout.session.completed", t, paid).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        requests(&stripe, "DELETE", "/v1/subscriptions/sub_far").await,
        0
    );
}

#[tokio::test]
async fn a_cancel_that_fails_is_tried_again_with_the_next_delivery() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "free").await;
    stripe_sells(&stripe, "cs_again").await;
    Mock::given(method("DELETE"))
        .and(path("/v1/subscriptions/sub_again"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&stripe)
        .await;
    stripe_has(
        &stripe,
        &subscription("sub_again", "cus_again", PRO, "active", t),
    )
    .await;
    let checkout = as_tenant(
        &app,
        &org.key,
        "POST",
        "/billing/checkout",
        Some(json!({"plan": "pro"})),
    );
    let (status, _) = with_stripe_api_base(stripe.uri(), checkout).await;
    assert_eq!(status, StatusCode::OK);
    as_admin(&app, &stripe, "DELETE", &format!("/{}", org.org_id), None).await;

    let paid = paid_checkout("cs_again", &org.org_id, "cus_again", "sub_again");
    let (first, _) = deliver(&app, &stripe, "checkout.session.completed", t, paid.clone()).await;
    assert!(
        first.is_server_error(),
        "{first}: Stripe would not send it again"
    );
    let (second, _) = deliver(&app, &stripe, "checkout.session.completed", t, paid).await;
    assert_eq!(second, StatusCode::OK);
    assert_eq!(
        requests(&stripe, "DELETE", "/v1/subscriptions/sub_again").await,
        2
    );
}

#[tokio::test]
async fn a_late_checkout_wins_when_it_was_bought_last() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = a_while_ago();
    // (created at Stripe: current, bought) -> who stays
    for (current_created, bought_created, stays, goes) in [
        (t - 500, t - 100, "sub_new", "sub_old"),
        (t - 100, t - 500, "sub_old", "sub_new"),
    ] {
        let stripe = MockServer::start().await;
        let org = seed_tenant(db.pool(), "starter").await;
        // An event of the subscription the org is on was applied at `t`.
        on_subscription(db.pool(), &org.org_id, "cus_late", "sub_old", t).await;
        stripe_has(
            &stripe,
            &subscription("sub_old", "cus_late", STARTER, "active", current_created),
        )
        .await;
        stripe_has(
            &stripe,
            &subscription("sub_new", "cus_late", PRO, "active", bought_created),
        )
        .await;

        let paid = paid_checkout("cs_late", &org.org_id, "cus_late", "sub_new");
        let (status, body) =
            deliver(&app, &stripe, "checkout.session.completed", t - 60, paid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let plan = if stays == "sub_new" { "pro" } else { "starter" };
        assert_eq!(
            billing(db.pool(), &org.org_id).await,
            format!("{plan}|{stays}|active")
        );
        let gone = format!("/v1/subscriptions/{goes}");
        assert_eq!(
            requests(&stripe, "DELETE", &gone).await,
            1,
            "both subscriptions charge"
        );
        let kept = format!("/v1/subscriptions/{stays}");
        assert_eq!(requests(&stripe, "DELETE", &kept).await, 0);
        sqlx::query("UPDATE organizations SET stripe_customer_id = NULL WHERE id = $1")
            .bind(&org.org_id)
            .execute(db.pool())
            .await
            .unwrap();
    }
}

/// A checkout is paid while the organization is being deleted. Its subscription is
/// cancelled with the others, whichever way the organization goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkout_during_a_delete_does_not_go_on_charging() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    for way in ["soft", "hard", "own"] {
        let stripe = MockServer::start().await;
        let t = a_while_ago();
        let org = seed_tenant(db.pool(), "starter").await;
        let (cus, new) = (format!("cus_{way}"), format!("sub_new_{way}"));
        on_subscription(db.pool(), &org.org_id, &cus, "sub_first", t).await;
        // Stripe takes its time to cancel the first one.
        Mock::given(method("DELETE"))
            .and(path("/v1/subscriptions/sub_first"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"status": "canceled"}))
                    .set_delay(Duration::from_millis(1500)),
            )
            .mount(&stripe)
            .await;
        stripe_has(&stripe, &subscription(&new, &cus, PRO, "active", t + 5)).await;
        // Sold by this server, so it is cancelled also when it comes after the delete.
        let session = format!("cs_race_{way}");
        sqlx::query(
            "INSERT INTO stripe_checkout_sessions (session_id, organization_id) VALUES ($1, $2)",
        )
        .bind(&session)
        .bind(&org.org_id)
        .execute(db.pool())
        .await
        .unwrap();

        let delete = {
            let (app, base, org_id, key) = (
                app.clone(),
                stripe.uri(),
                org.org_id.clone(),
                org.key.clone(),
            );
            tokio::spawn(async move {
                let bearer = format!("Bearer {key}");
                let (uri, header) = match way {
                    "soft" => (
                        format!("/api/v1/admin/organizations/{org_id}"),
                        ("X-Admin-Key", ADMIN),
                    ),
                    "hard" => (
                        format!("/api/v1/admin/organizations/{org_id}?hard_delete=true"),
                        ("X-Admin-Key", ADMIN),
                    ),
                    _ => (
                        format!("/api/v1/organizations/{org_id}"),
                        ("Authorization", bearer.as_str()),
                    ),
                };
                with_stripe_api_base(base, call(&app, "DELETE", &uri, &[header], None)).await
            })
        };
        for _ in 0..100 {
            if requests(&stripe, "DELETE", "/v1/subscriptions/sub_first").await > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let paid = paid_checkout(&session, &org.org_id, &cus, &new);
        deliver(&app, &stripe, "checkout.session.completed", t + 10, paid).await;

        let (status, body) = delete.await.unwrap();
        assert!(status.is_success(), "{way}: {status} {body}");
        let route = format!("/v1/subscriptions/{new}");
        assert!(
            requests(&stripe, "DELETE", &route).await > 0,
            "{way}: the new subscription goes on charging"
        );
        let left: Option<String> =
            sqlx::query_scalar("SELECT plan_tier FROM organizations WHERE id = $1")
                .bind(&org.org_id)
                .fetch_optional(db.pool())
                .await
                .unwrap();
        let expected = (way == "soft").then(|| "deleted".to_string());
        assert_eq!(left, expected, "{way}");
    }
}

/// Whoever gives up on a payment and tries again has a newer subscription that
/// never paid. The checkout that was paid stays, however late its event arrives.
#[tokio::test]
async fn a_paid_checkout_wins_against_a_newer_attempt() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = a_while_ago();
    for status in ["incomplete", "unpaid"] {
        let stripe = MockServer::start().await;
        let org = seed_tenant(db.pool(), "free").await;
        let (cus, paid_sub) = (format!("cus_{status}"), format!("sub_paid_{status}"));
        on_subscription(db.pool(), &org.org_id, &cus, "sub_try", t).await;
        sqlx::query("UPDATE organizations SET stripe_subscription_status = $2 WHERE id = $1")
            .bind(&org.org_id)
            .bind(status)
            .execute(db.pool())
            .await
            .unwrap();
        let attempt = subscription("sub_try", &cus, PRO, status, t - 10);
        stripe_has(&stripe, &attempt).await;
        let bought = subscription(&paid_sub, &cus, PRO, "active", t - 500);
        stripe_has(&stripe, &bought).await;

        let paid = paid_checkout("cs_paid", &org.org_id, &cus, &paid_sub);
        let (answer, body) =
            deliver(&app, &stripe, "checkout.session.completed", t - 400, paid).await;
        assert_eq!(answer, StatusCode::OK, "{body}");
        assert_eq!(
            billing(db.pool(), &org.org_id).await,
            format!("pro|{paid_sub}|active")
        );
        let kept = format!("/v1/subscriptions/{paid_sub}");
        assert_eq!(requests(&stripe, "DELETE", &kept).await, 0);
    }
}

/// Of the pages a customer has opened only the newest can be paid, and none once
/// one was.
#[tokio::test]
async fn only_one_checkout_page_can_be_paid() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let org = seed_tenant(db.pool(), "free").await;
    for session in ["cs_one", "cs_two"] {
        stripe_sells(&stripe, session).await;
        let body = Some(json!({"plan": "pro"}));
        let request = as_tenant(&app, &org.key, "POST", "/billing/checkout", body);
        let (status, body) = with_stripe_api_base(stripe.uri(), request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let closed = |session: &str| format!("/v1/checkout/sessions/{session}/expire");
    assert_eq!(requests(&stripe, "POST", &closed("cs_one")).await, 1);
    assert_eq!(requests(&stripe, "POST", &closed("cs_two")).await, 0);

    // The first was paid at the last moment.
    let t = a_while_ago();
    stripe_has(&stripe, &subscription("sub_1", "cus_1", PRO, "active", t)).await;
    let paid = paid_checkout("cs_one", &org.org_id, "cus_1", "sub_1");
    let (status, body) = deliver(&app, &stripe, "checkout.session.completed", t, paid).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(requests(&stripe, "POST", &closed("cs_two")).await, 1);
}

// ---------------------------------------------------------------------------
// Order of events
// ---------------------------------------------------------------------------

/// A plan somebody was given, before the server wrote that down, is not lost to a
/// payment that never succeeded, nor to the end of a subscription for another plan.
#[tokio::test]
async fn an_attempt_that_was_never_paid_takes_no_plan_away() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let given = |cus: &'static str| {
        let (db, cus) = (&db, cus);
        async move {
            let org = seed_tenant(db.pool(), "pro").await;
            sqlx::query("UPDATE organizations SET stripe_customer_id = $2 WHERE id = $1")
                .bind(&org.org_id)
                .bind(cus)
                .execute(db.pool())
                .await
                .unwrap();
            org.org_id
        }
    };

    let org = given("cus_g1").await;
    for (at, status) in [(1, "incomplete"), (2, "incomplete_expired")] {
        let attempt = subscription("sub_g1", "cus_g1", STARTER, status, t);
        deliver(
            &app,
            &stripe,
            "customer.subscription.updated",
            t + at,
            attempt,
        )
        .await;
    }
    assert_eq!(billing(db.pool(), &org).await, "pro|-|incomplete_expired");

    let org = given("cus_g2").await;
    let attempt = subscription("sub_g2", "cus_g2", STARTER, "incomplete", t);
    deliver(&app, &stripe, "customer.subscription.created", t, attempt).await;
    let failed = json!({"id": "cs_g2", "subscription": "sub_g2", "customer": "cus_g2"});
    let kind = "checkout.session.async_payment_failed";
    deliver(&app, &stripe, kind, t + 1, failed).await;
    assert_eq!(billing(db.pool(), &org).await, "pro|-|incomplete_expired");

    // The end of a subscription ends the plan it paid for, and no other.
    for (cus, price, plan) in [("cus_g3", STARTER, "pro"), ("cus_g4", PRO, "free")] {
        let org = given(cus).await;
        let ended = subscription("sub_old", cus, price, "canceled", t - 900);
        deliver(&app, &stripe, "customer.subscription.deleted", t, ended).await;
        assert_eq!(billing(db.pool(), &org).await, format!("{plan}|-|canceled"));
    }
}

/// An operator sends the plan again that they set by hand over a live subscription
/// long ago. Stripe is asked what that one pays for, so the plan is kept.
#[tokio::test]
async fn a_plan_set_by_hand_before_is_kept_once_it_is_sent_again() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "pro").await;
    on_subscription(db.pool(), &org.org_id, "cus_h", "sub_h", t).await;
    let uri = format!("/{}", org.org_id);
    let again = || Some(json!({"plan_tier": "pro"}));

    // Not while Stripe cannot be asked: the plan would be lost without a word.
    let down = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&down)
        .await;
    let (status, body) = as_admin(&app, &down, "PATCH", &uri, again()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");

    let paid = subscription("sub_h", "cus_h", STARTER, "active", t);
    stripe_has(&stripe, &paid).await;
    let (status, body) = as_admin(&app, &stripe, "PATCH", &uri, again()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deliver(&app, &stripe, "customer.subscription.updated", t + 1, paid).await;
    assert_eq!(billing(db.pool(), &org.org_id).await, "pro|sub_h|active");
    let (_, body) = as_admin(&app, &stripe, "GET", &uri, None).await;
    assert_eq!(body["plan_set_by_operator"], true, "{body}");
}

/// No price stands for `enterprise`: whoever has it got it by hand.
#[tokio::test]
async fn enterprise_plans_from_before_count_as_set_by_hand() {
    let db = TestDatabase::new().await;
    let (given, other) = (
        seed_tenant(db.pool(), "enterprise").await,
        seed_tenant(db.pool(), "pro").await,
    );
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::raw_sql(include_str!(
        "../migrations/20261228100100_mark_plans_set_by_hand.sql"
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    for (org, expected) in [(&given, true), (&other, false)] {
        let marked: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM operator_plans WHERE organization_id = $1)",
        )
        .bind(&org.org_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(marked, expected);
    }
}

/// The news of a failed payment can arrive after the customer has paid.
#[tokio::test]
async fn a_late_payment_failure_does_not_read_as_overdue() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let t = a_while_ago();
    for status in ["active", "past_due"] {
        let stripe = MockServer::start().await;
        let org = seed_tenant(db.pool(), "pro").await;
        let cus = format!("cus_f_{status}");
        on_subscription(db.pool(), &org.org_id, &cus, "sub_f", t).await;
        stripe_has(&stripe, &subscription("sub_f", &cus, PRO, status, t)).await;
        let invoice = json!({"id": "in_1", "customer": cus, "subscription": "sub_f"});
        let (answer, body) = deliver(&app, &stripe, "invoice.payment_failed", t + 5, invoice).await;
        assert_eq!(answer, StatusCode::OK, "{body}");
        assert_eq!(
            billing(db.pool(), &org.org_id).await,
            format!("pro|sub_f|{status}")
        );
    }
}

/// Events of customers nobody here knows are repeated for an hour, not for a day:
/// a Stripe account can serve other products as well.
#[tokio::test]
async fn events_of_unknown_customers_are_repeated_for_an_hour() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    for (age, expected) in [(1800, StatusCode::CONFLICT), (4000, StatusCode::OK)] {
        let foreign = subscription("sub_z", "cus_z", "price_other", "active", now - age);
        let kind = "customer.subscription.updated";
        let (status, body) = deliver(&app, &stripe, kind, now - age, foreign).await;
        assert_eq!(status, expected, "{body}");
    }
}

#[tokio::test]
async fn an_ended_subscription_does_not_come_back() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "pro").await;
    on_subscription(db.pool(), &org.org_id, "cus_end", "sub_end", t - 10).await;

    let ended = subscription("sub_end", "cus_end", PRO, "canceled", t);
    let (status, _) = deliver(&app, &stripe, "customer.subscription.deleted", t, ended).await;
    assert_eq!(status, StatusCode::OK);
    // Of the same second, and a later one that Stripe dated wrongly for us.
    for created in [t, t + 1] {
        let before = subscription("sub_end", "cus_end", PRO, "past_due", t);
        let (status, body) = deliver(
            &app,
            &stripe,
            "customer.subscription.updated",
            created,
            before,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(billing(db.pool(), &org.org_id).await, "free|-|canceled");
    }
}

#[tokio::test]
async fn a_paid_subscription_never_reads_as_incomplete_again() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "free").await;
    sqlx::query("UPDATE organizations SET stripe_customer_id = 'cus_inc' WHERE id = $1")
        .bind(&org.org_id)
        .execute(db.pool())
        .await
        .unwrap();
    for (kind, state) in [("updated", "active"), ("created", "incomplete")] {
        let object = subscription("sub_inc", "cus_inc", PRO, state, t);
        let kind = format!("customer.subscription.{kind}");
        let (status, body) = deliver(&app, &stripe, &kind, t, object).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(billing(db.pool(), &org.org_id).await, "pro|sub_inc|active");
}

#[tokio::test]
async fn two_changes_of_one_second_are_settled_by_asking_stripe() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "starter").await;
    on_subscription(db.pool(), &org.org_id, "cus_two", "sub_two", t - 10).await;
    // Starter to Pro is the last change; its event arrives first.
    stripe_has(
        &stripe,
        &subscription("sub_two", "cus_two", PRO, "active", t - 90),
    )
    .await;
    for price in [PRO, STARTER] {
        let object = subscription("sub_two", "cus_two", price, "active", t - 90);
        let (status, body) =
            deliver(&app, &stripe, "customer.subscription.updated", t, object).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(billing(db.pool(), &org.org_id).await, "pro|sub_two|active");
}

#[tokio::test]
async fn an_answer_from_stripe_does_not_overwrite_a_later_event() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "free").await;
    // Stripe answers `active`, slowly; the end of the subscription arrives meanwhile.
    Mock::given(method("GET"))
        .and(path("/v1/subscriptions/sub_slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(subscription("sub_slow", "cus_slow", PRO, "active", t))
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&stripe)
        .await;
    let paid = paid_checkout("cs_slow", &org.org_id, "cus_slow", "sub_slow");
    let ended = subscription("sub_slow", "cus_slow", PRO, "canceled", t);
    let (checkout, end) = tokio::join!(
        deliver(&app, &stripe, "checkout.session.completed", t, paid),
        async {
            while requests(&stripe, "GET", "/v1/subscriptions/sub_slow").await == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            deliver(&app, &stripe, "customer.subscription.deleted", t + 5, ended).await
        }
    );
    assert_eq!(end.0, StatusCode::OK, "{}", end.1);
    assert_eq!(checkout.0, StatusCode::OK, "{}", checkout.1);
    assert_eq!(billing(db.pool(), &org.org_id).await, "free|-|canceled");
}

#[tokio::test]
async fn an_unpaid_subscription_stays_known_until_it_ends() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "pro").await;
    on_subscription(db.pool(), &org.org_id, "cus_unp", "sub_unp", t - 10).await;
    stripe_has(
        &stripe,
        &subscription("sub_unp", "cus_unp", PRO, "unpaid", t),
    )
    .await;

    let unpaid = subscription("sub_unp", "cus_unp", PRO, "unpaid", t);
    deliver(
        &app,
        &stripe,
        "customer.subscription.updated",
        t,
        unpaid.clone(),
    )
    .await;
    assert_eq!(billing(db.pool(), &org.org_id).await, "free|sub_unp|unpaid");
    // The next attempt fails as well: nothing changes.
    let invoice = json!({"customer": "cus_unp", "subscription": "sub_unp"});
    deliver(&app, &stripe, "invoice.payment_failed", t + 1, invoice).await;
    assert_eq!(billing(db.pool(), &org.org_id).await, "free|sub_unp|unpaid");
    // The customer pays the open invoice in the portal.
    let active = subscription("sub_unp", "cus_unp", PRO, "active", t);
    deliver(
        &app,
        &stripe,
        "customer.subscription.updated",
        t + 2,
        active,
    )
    .await;
    assert_eq!(billing(db.pool(), &org.org_id).await, "pro|sub_unp|active");

    deliver(
        &app,
        &stripe,
        "customer.subscription.updated",
        t + 3,
        unpaid,
    )
    .await;
    let uri = format!("/{}?hard_delete=true", org.org_id);
    let (status, body) = as_admin(&app, &stripe, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        requests(&stripe, "DELETE", "/v1/subscriptions/sub_unp").await,
        1
    );
}

#[tokio::test]
async fn a_failed_first_payment_can_still_be_cleared() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "free").await;
    on_subscription(db.pool(), &org.org_id, "cus_1st", "sub_1st", t).await;
    sqlx::query("UPDATE organizations SET stripe_subscription_status = 'incomplete' WHERE id = $1")
        .bind(&org.org_id)
        .execute(db.pool())
        .await
        .unwrap();
    let invoice = json!({"customer": "cus_1st", "subscription": "sub_1st"});
    deliver(&app, &stripe, "invoice.payment_failed", t + 1, invoice).await;
    assert_eq!(
        billing(db.pool(), &org.org_id).await,
        "free|sub_1st|incomplete"
    );
    let session = json!({"id": "cs_1st", "customer": "cus_1st", "subscription": "sub_1st"});
    deliver(
        &app,
        &stripe,
        "checkout.session.async_payment_failed",
        t + 2,
        session,
    )
    .await;
    assert_eq!(
        billing(db.pool(), &org.org_id).await,
        "free|-|incomplete_expired"
    );
}

// ---------------------------------------------------------------------------
// Plans an operator set
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_plan_set_by_an_operator_survives_stripe_events() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "starter").await;
    on_subscription(db.pool(), &org.org_id, "cus_op", "sub_op", t).await;
    let uri = format!("/{}", org.org_id);
    let set = |plan: &str| Some(json!({ "plan_tier": plan }));
    let event = |price: &str, status: &str| subscription("sub_op", "cus_op", price, status, t);
    stripe_has(&stripe, &event(STARTER, "active")).await;

    let (status, body) = as_admin(&app, &stripe, "PATCH", &uri, set("enterprise")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deliver(
        &app,
        &stripe,
        "customer.subscription.updated",
        t + 1,
        event(STARTER, "active"),
    )
    .await;
    assert_eq!(
        billing(db.pool(), &org.org_id).await,
        "enterprise|sub_op|active"
    );
    // It has a paid plan already: a checkout would only charge for less.
    let (status, body) = with_stripe_api_base(
        stripe.uri(),
        as_tenant(
            &app,
            &org.key,
            "POST",
            "/billing/checkout",
            Some(json!({"plan": "pro"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Back to the plan the subscription pays for: Stripe owns the plan again.
    as_admin(&app, &stripe, "PATCH", &uri, set("starter")).await;
    deliver(
        &app,
        &stripe,
        "customer.subscription.updated",
        t + 2,
        event(PRO, "active"),
    )
    .await;
    assert_eq!(billing(db.pool(), &org.org_id).await, "pro|sub_op|active");

    // The end of the subscription does not end a plan it never paid for.
    as_admin(&app, &stripe, "PATCH", &uri, set("enterprise")).await;
    deliver(
        &app,
        &stripe,
        "customer.subscription.deleted",
        t + 3,
        event(PRO, "canceled"),
    )
    .await;
    assert_eq!(
        billing(db.pool(), &org.org_id).await,
        "enterprise|-|canceled"
    );
}

#[tokio::test]
async fn a_subscription_linked_by_hand_is_canceled_with_the_organization() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let org = seed_tenant(db.pool(), "free").await;
    sqlx::query("UPDATE organizations SET stripe_subscription_status = 'canceled' WHERE id = $1")
        .bind(&org.org_id)
        .execute(db.pool())
        .await
        .unwrap();
    // Stripe does not answer while the operator links it, so its status stays unknown.
    Mock::given(method("DELETE"))
        .and(path("/v1/subscriptions/sub_hand"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "canceled"})))
        .mount(&stripe)
        .await;
    let uri = format!("/{}", org.org_id);
    let link =
        Some(json!({"stripe_customer_id": "cus_hand", "stripe_subscription_id": "sub_hand"}));
    let (status, body) = as_admin(&app, &stripe, "PATCH", &uri, link).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = as_admin(&app, &stripe, "DELETE", &uri, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        requests(&stripe, "DELETE", "/v1/subscriptions/sub_hand").await,
        1
    );
}

#[tokio::test]
async fn a_bought_plan_replaces_a_free_one_set_by_an_operator() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "starter").await;
    on_subscription(db.pool(), &org.org_id, "cus_buy", "sub_was", t).await;
    let uri = format!("/{}", org.org_id);
    let renewal = subscription("sub_was", "cus_buy", STARTER, "active", t - 90);
    stripe_has(&stripe, &renewal).await;
    as_admin(
        &app,
        &stripe,
        "PATCH",
        &uri,
        Some(json!({"plan_tier": "free"})),
    )
    .await;
    deliver(
        &app,
        &stripe,
        "customer.subscription.updated",
        t + 1,
        renewal,
    )
    .await;
    assert_eq!(billing(db.pool(), &org.org_id).await, "free|sub_was|active");

    stripe_has(
        &stripe,
        &subscription("sub_buy", "cus_buy", PRO, "active", t + 2),
    )
    .await;
    let paid = paid_checkout("cs_buy", &org.org_id, "cus_buy", "sub_buy");
    let (status, body) = deliver(&app, &stripe, "checkout.session.completed", t + 2, paid).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org.org_id).await, "pro|sub_buy|active");
}

/// The event of the subscription may come before the one of the checkout. The plan
/// that an operator set before the purchase then stayed, and the customer paid for
/// another one. A plan set after the purchase stays, also when the event is repeated.
#[tokio::test]
async fn a_bought_plan_replaces_the_operators_in_whatever_order_the_events_come() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let t = a_while_ago();
    let org = seed_tenant(db.pool(), "free").await;
    sqlx::query("UPDATE organizations SET stripe_customer_id = 'cus_back' WHERE id = $1")
        .bind(&org.org_id)
        .execute(db.pool())
        .await
        .unwrap();
    let uri = format!("/{}", org.org_id);
    let starter = Some(json!({"plan_tier": "starter"}));
    as_admin(&app, &stripe, "PATCH", &uri, starter.clone()).await;
    sqlx::query("UPDATE operator_plans SET set_at = to_timestamp($1)")
        .bind(t as f64)
        .execute(db.pool())
        .await
        .unwrap();

    let bought = subscription("sub_back", "cus_back", PRO, "active", t + 5);
    stripe_has(&stripe, &bought).await;
    deliver(
        &app,
        &stripe,
        "customer.subscription.created",
        t + 5,
        bought,
    )
    .await;
    let paid = || paid_checkout("cs_back", &org.org_id, "cus_back", "sub_back");
    let (status, body) = deliver(&app, &stripe, "checkout.session.completed", t + 6, paid()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org.org_id).await, "pro|sub_back|active");

    as_admin(&app, &stripe, "PATCH", &uri, starter).await;
    deliver(&app, &stripe, "checkout.session.completed", t + 6, paid()).await;
    assert_eq!(
        billing(db.pool(), &org.org_id).await,
        "starter|sub_back|active"
    );
}

/// A Stripe event and an operator's change of something else must both stay.
#[tokio::test]
async fn an_admin_change_does_not_write_back_what_it_read_before() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let org = seed_tenant(db.pool(), "free").await;
    let mut other = db.pool().begin().await.unwrap();
    sqlx::query(
        "UPDATE organizations SET plan_tier = 'pro', stripe_subscription_id = 'sub_race', \
         stripe_customer_id = 'cus_race', settings = settings || '{\"theme\": \"dark\"}' WHERE id = $1",
    )
    .bind(&org.org_id)
    .execute(&mut *other)
    .await
    .unwrap();
    let uri = format!("/{}", org.org_id);
    let limits = Some(json!({"custom_limits": {"max_queues": 7}}));
    let (patched, ()) = tokio::join!(as_admin(&app, &stripe, "PATCH", &uri, limits), async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        other.commit().await.unwrap();
    });
    assert_eq!(patched.0, StatusCode::OK, "{}", patched.1);
    assert_eq!(patched.1["plan_tier"], "pro");
    assert_eq!(patched.1["stripe_subscription_id"], "sub_race");
    assert_eq!(patched.1["settings"]["theme"], "dark");
    assert_eq!(patched.1["custom_limits"]["max_queues"], 7);
}

// ---------------------------------------------------------------------------
// Organizations
// ---------------------------------------------------------------------------

/// The part of the migrations that cleans up and adds the unique index, run
/// again on a table as an older version could have left it.
#[tokio::test]
async fn the_older_organization_keeps_a_shared_login_email() {
    let db = TestDatabase::new().await;
    let pool = db.pool();
    sqlx::query("DROP INDEX uq_organizations_login_email")
        .execute(pool)
        .await
        .expect("the index exists");
    for (id, email, plan, verified) in [
        ("second", "Shared@Example.com", "pro", Some(200)),
        ("first", "shared@example.com", "free", Some(100)),
        ("gone", "shared@example.com", "deleted", Some(50)),
        ("typed", "shared@example.com", "free", None),
        ("tie-b", "tie@example.com", "free", Some(100)),
        ("tie-a", "tie@example.com", "free", Some(100)),
        ("alone", "alone@example.com", "free", Some(100)),
    ] {
        sqlx::query(
            "INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at) \
             VALUES ($1, $1, $1, $3, $2, to_timestamp($4::BIGINT))",
        )
        .bind(id)
        .bind(email)
        .bind(plan)
        .bind(verified)
        .execute(pool)
        .await
        .unwrap();
    }
    let migration =
        include_str!("../migrations/20261227100100_one_organization_per_login_email.sql");
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(migration).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();

    let verified: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, billing_email FROM organizations \
         WHERE billing_email_verified_at IS NOT NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let ids: Vec<&str> = verified.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["alone", "first", "gone", "tie-a"]);
    let kept: String =
        sqlx::query_scalar("SELECT billing_email FROM organizations WHERE id = 'second'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(kept, "Shared@Example.com", "the address itself stays");
}

async fn verified_with(pool: &sqlx::PgPool, email: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM organizations WHERE lower(billing_email) = $1 \
         AND billing_email_verified_at IS NOT NULL AND plan_tier <> 'deleted'",
    )
    .bind(email)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn one_address_signs_up_once_even_at_the_same_moment() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let mut signups = Vec::new();
    for n in 0..4 {
        let token = format!("token-{n}-{}", uuid::Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO email_login_codes (email, code, expires_at) \
             VALUES ('twice@example.com', $1, NOW() + INTERVAL '10 minutes')",
        )
        .bind(format!("signup:{token}"))
        .execute(db.pool())
        .await
        .unwrap();
        let app = app.clone();
        signups.push(tokio::spawn(async move {
            let body =
                json!({"signup_token": token, "name": "Twice", "slug": format!("twice-{n}")});
            call(
                &app,
                "POST",
                "/api/v1/auth/signup/complete",
                &[],
                Some(body),
            )
            .await
        }));
    }
    let mut answers = Vec::new();
    for signup in signups {
        answers.push(signup.await.unwrap());
    }
    let created = answers
        .iter()
        .filter(|a| a.0 == StatusCode::CREATED)
        .count();
    assert_eq!(created, 1, "{answers:?}");
    for (status, body) in answers.iter().filter(|a| a.0 != StatusCode::CREATED) {
        assert_eq!(*status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["message"].as_str().unwrap().contains("email"),
            "{body}"
        );
    }
    assert_eq!(verified_with(db.pool(), "twice@example.com").await, 1);
    // A refused signup keeps its token.
    let unused: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_login_codes WHERE code LIKE 'signup:%' AND used_at IS NULL",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(unused, 3);
}

/// The other organization gets the address between this one's check and its write.
#[tokio::test]
async fn a_login_email_taken_meanwhile_is_a_conflict() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let org = seed_tenant(db.pool(), "free").await;
    let other = seed_tenant(db.pool(), "free").await;
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query("UPDATE organizations SET billing_email = 'wanted@example.com' WHERE id = $1")
        .bind(&other.org_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let uri = format!("/{}", org.org_id);
    let wanted = Some(json!({"billing_email": "wanted@example.com"}));
    let ((status, body), ()) =
        tokio::join!(as_admin(&app, &stripe, "PATCH", &uri, wanted), async {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            tx.commit().await.unwrap();
        });
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(verified_with(db.pool(), "wanted@example.com").await, 1);
}

#[tokio::test]
async fn a_rename_does_not_bring_back_an_old_webhook_token() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let org = seed_tenant(db.pool(), "free").await;
    let token = "SELECT settings->>'webhook_token' FROM organizations WHERE id = $1";

    // The token is replaced while the rename is on its way.
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query(
        "UPDATE organizations SET settings = settings || '{\"webhook_token\": \"whk_new\"}' WHERE id = $1",
    )
    .bind(&org.org_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    let uri = format!("/organizations/{}", org.org_id);
    let rename = Some(json!({"name": "Renamed"}));
    let ((status, body), ()) =
        tokio::join!(as_tenant(&app, &org.key, "PUT", &uri, rename), async {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            tx.commit().await.unwrap();
        });
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored: String = sqlx::query_scalar(token)
        .bind(&org.org_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(stored, "whk_new");

    // And a settings change while the token is replaced through the API.
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query(
        "UPDATE organizations SET settings = settings || '{\"theme\": \"dark\"}' WHERE id = $1",
    )
    .bind(&org.org_id)
    .execute(&mut *tx)
    .await
    .unwrap();
    let uri = "/organizations/webhook-token/regenerate";
    let ((status, body), ()) = tokio::join!(as_tenant(&app, &org.key, "POST", uri, None), async {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        tx.commit().await.unwrap();
    });
    assert_eq!(status, StatusCode::OK, "{body}");
    let settings: Value = sqlx::query_scalar("SELECT settings FROM organizations WHERE id = $1")
        .bind(&org.org_id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(settings["theme"], "dark");
    assert_eq!(settings["webhook_token"], body["webhook_token"]);
}

#[tokio::test]
async fn a_worker_key_does_not_read_the_billing_account() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let org = seed_tenant(db.pool(), "starter").await;
    on_subscription(db.pool(), &org.org_id, "cus_acc", "sub_acc", a_while_ago()).await;
    sqlx::query(
        "UPDATE organizations SET pending_billing_email = 'next@example.com' WHERE id = $1",
    )
    .bind(&org.org_id)
    .execute(db.pool())
    .await
    .unwrap();
    let worker = seed_key(db.pool(), &org.org_id, &["emails"]).await;
    let uri = format!("/organizations/{}", org.org_id);
    let account = [
        "billing_email",
        "billing_email_verified_at",
        "pending_billing_email",
        "stripe_customer_id",
        "stripe_subscription_id",
        "stripe_subscription_status",
    ];
    let (status, body) = as_tenant(&app, &org.key, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(account.iter().all(|f| body[*f].is_string()), "{body}");
    let (status, body) = as_tenant(&app, &worker, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        account.iter().all(|f| body.get(*f) == Some(&Value::Null)),
        "{body}"
    );
    assert_eq!(body["plan_tier"], "starter");

    // A key without a queue list may do everything, so it is an owner.
    let (_, members) = as_tenant(&app, &org.key, "GET", &format!("{uri}/members"), None).await;
    let mut roles: Vec<&str> = members
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    roles.sort();
    assert_eq!(roles, ["member", "owner"], "{members}");
}

#[tokio::test]
async fn limits_of_a_key_can_be_changed_and_removed() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let org = seed_tenant(db.pool(), "free").await;
    let new_key = Some(json!({"name": "ci", "rate_limit": 30}));
    let (status, body) = as_tenant(&app, &org.key, "POST", "/api-keys", new_key).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let uri = format!("/api-keys/{}", body["id"].as_str().unwrap());
    let put = |body: Value| as_tenant(&app, &org.key, "PUT", &uri, Some(body));

    let (_, body) = put(json!({"expires_at": "2099-01-01T00:00:00Z"})).await;
    assert_eq!(body["expires_at"], "2099-01-01T00:00:00Z", "{body}");
    assert_eq!(
        body["rate_limit"], 30,
        "a field that is left out stays: {body}"
    );
    let (_, body) = put(json!({"rate_limit": null, "expires_at": null})).await;
    assert_eq!(
        (&body["rate_limit"], &body["expires_at"]),
        (&Value::Null, &Value::Null)
    );
    for bad in [
        json!({"rate_limit": 0}),
        json!({"expires_at": "2020-01-01T00:00:00Z"}),
    ] {
        let (status, body) = put(bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "VALIDATION_ERROR");
    }

    // An expired key left the plan's cap; extending it takes a place again.
    let max: i64 = spooled_backend::config::PlanLimits::free()
        .max_api_keys
        .unwrap()
        .into();
    sqlx::query("UPDATE api_keys SET expires_at = NOW() - INTERVAL '1 day' WHERE name = 'ci'")
        .execute(db.pool())
        .await
        .unwrap();
    for _ in 1..max {
        seed_key(db.pool(), &org.org_id, &[]).await;
    }
    let (status, body) = put(json!({"expires_at": null})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "QUOTA_EXCEEDED");
}

/// Browsers show an answer without CORS headers as a network error.
#[tokio::test]
async fn a_request_that_takes_too_long_gets_a_readable_answer() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let org = seed_tenant(db.pool(), "free").await;
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query("UPDATE organizations SET name = 'held' WHERE id = $1")
        .bind(&org.org_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let request = Request::builder()
        .method("PUT")
        .uri(format!("/api/v1/organizations/{}", org.org_id))
        .header("Authorization", format!("Bearer {}", org.key))
        .header("Origin", "https://dashboard.example")
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"name": "Renamed"}"#))
        .unwrap();
    let waiting = tokio::spawn(app.clone().oneshot(request));
    tokio::time::sleep(Duration::from_secs(2)).await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    let response = waiting.await.unwrap().unwrap();
    tokio::time::resume();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(response
        .headers()
        .contains_key("access-control-allow-origin"));
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).expect("a JSON body");
    assert_eq!(body["code"], "REQUEST_TIMEOUT", "{body}");
    assert!(body["message"].is_string(), "{body}");
}

// ---------------------------------------------------------------------------
// Admin routes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_admin_key_keeps_its_expiry_and_its_rate_limit() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let org = seed_tenant(db.pool(), "free").await;
    let uri = format!("/{}/api-keys", org.org_id);
    let expires = chrono::Utc::now() + chrono::Duration::hours(24);
    let wanted = json!({"name": "support", "expires_at": expires.to_rfc3339(), "rate_limit": 30});
    let (status, body) = as_admin(&app, &stripe, "POST", &uri, Some(wanted)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["rate_limit"], 30);
    let answered: chrono::DateTime<chrono::Utc> = body["expires_at"]
        .as_str()
        .expect("an expiry")
        .parse()
        .unwrap();
    assert!((expires - answered).num_seconds() < 1);
    let (rate_limit, expires_at): (Option<i32>, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT rate_limit, expires_at FROM api_keys WHERE id = $1")
            .bind(body["id"].as_str().unwrap())
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(rate_limit, Some(30));
    assert!(expires_at.is_some(), "a one-day key works for ever");

    let (_, body) = as_admin(&app, &stripe, "POST", &uri, Some(json!({"name": "plain"}))).await;
    assert_eq!(
        (&body["expires_at"], &body["rate_limit"]),
        (&Value::Null, &Value::Null)
    );
    for bad in [
        json!({"name": "past", "expires_at": "2020-01-01T00:00:00Z"}),
        json!({"name": "never", "rate_limit": 0}),
    ] {
        let (status, body) = as_admin(&app, &stripe, "POST", &uri, Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
}

#[tokio::test]
async fn admin_routes_refuse_what_they_would_ignore() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let org = seed_tenant(db.pool(), "free").await;
    let one = format!("/{}", org.org_id);
    let keys = format!("{one}/api-keys");
    let new = |extra: &str| json!({"name": "New one", "slug": "new-one", extra: true});
    for (verb, uri, body) in [
        ("PATCH", one.as_str(), json!({"plan_teir": "pro"})),
        (
            "PATCH",
            one.as_str(),
            json!({"stripe_subscription_status": "active"}),
        ),
        (
            "POST",
            keys.as_str(),
            json!({"name": "k", "permissions": ["read"]}),
        ),
        ("POST", "", new("is_active")),
    ] {
        let (status, answer) = as_admin(&app, &stripe, verb, uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
        assert_eq!(answer["code"], "VALIDATION_ERROR");
        assert!(
            answer["message"]
                .as_str()
                .unwrap()
                .contains("unknown field"),
            "{answer}"
        );
    }

    // What the released clients offer is applied, or refused with a reason.
    let change = json!({"name": "Renamed", "is_active": true, "billing_email": null});
    let (status, body) = as_admin(&app, &stripe, "PATCH", &one, Some(change)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Renamed");
    let (status, body) = as_admin(
        &app,
        &stripe,
        "PATCH",
        &one,
        Some(json!({"is_active": false})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("suspended"),
        "{body}"
    );

    let full = json!({
        "name": "Complete", "slug": "complete", "plan_tier": "starter",
        "settings": {"theme": "dark", "webhook_token": "chosen"},
        "custom_limits": {"max_queues": 9}
    });
    let (status, body) = as_admin(&app, &stripe, "POST", "", Some(full)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let made = &body["organization"];
    assert_eq!(made["custom_limits"]["max_queues"], 9, "{made}");
    assert_eq!(made["settings"]["theme"], "dark", "{made}");
    assert!(
        made["settings"]["webhook_token"]
            .as_str()
            .unwrap()
            .starts_with("whk_"),
        "{made}"
    );
}

#[tokio::test]
async fn admin_input_is_checked_like_everybody_elses() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let stripe = MockServer::start().await;
    let org = seed_tenant(db.pool(), "free").await;
    let one = format!("/{}", org.org_id);
    let bad_mail = json!({"name": "New one", "slug": "new-one", "billing_email": "nobody"});
    for (verb, uri, body) in [
        ("GET", "?plan_tier=gold", None),
        (
            "PATCH",
            one.as_str(),
            Some(json!({"billing_email": "not an address"})),
        ),
        ("PATCH", one.as_str(), Some(json!({"billing_email": ""}))),
        (
            "PATCH",
            one.as_str(),
            Some(json!({"custom_limits": {"max_payload_size_bytes": 2_000_000}})),
        ),
        ("POST", "", Some(bad_mail)),
    ] {
        let (status, answer) = as_admin(&app, &stripe, verb, uri, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {body:?}: {answer}");
        assert_eq!(answer["code"], "VALIDATION_ERROR");
    }
    let (status, body) = as_admin(&app, &stripe, "GET", "?plan_tier=Free", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = body["organizations"].as_array().unwrap();
    assert!(
        listed.iter().any(|o| o["id"] == org.org_id.as_str()),
        "{body}"
    );
    assert!(listed.iter().all(|o| o["plan_tier"] == "free"), "{body}");

    // Numbers that cannot be read are an error, not zeros.
    sqlx::query("ALTER TABLE workers RENAME TO workers_away")
        .execute(db.pool())
        .await
        .unwrap();
    let (status, body) = as_admin(&app, &stripe, "GET", "", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rest_and_grpc_calls_count_in_the_same_limits() {
    use spooled_backend::cache::RedisCache;
    use spooled_backend::config::RedisSettings;
    use spooled_backend::grpc::proto::{self, worker_service_server::WorkerService};
    use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;

    let db = TestDatabase::new().await;
    let redis = TestRedis::new().await;
    let cache = RedisCache::connect(&RedisSettings {
        url: redis.url.clone(),
        pool_size: 4,
    })
    .await
    .expect("redis");
    let app = router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        Some(cache.clone()),
        Metrics::new(),
        settings(),
    ));
    let grpc = spooled_backend::grpc::services::WorkerServiceImpl::new(
        Arc::clone(&db.pool),
        Arc::new(Metrics::new()),
        Some(cache.clone()),
        Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 3, 4)),
        true,
        settings().worker,
    );
    let org = seed_tenant(db.pool(), "enterprise").await;
    let heartbeat = || {
        let mut request = tonic::Request::new(proto::HeartbeatRequest {
            worker_id: "nobody".to_string(),
            ..Default::default()
        });
        let key = org.key.parse().unwrap();
        request.metadata_mut().insert("x-api-key", key);
        grpc.heartbeat(request)
    };

    // The plan's bucket: each side fills the same key when it is not there. Its
    // tokens come back with time, so they are not counted here.
    let bucket = format!("rate_limit:org:{}", org.org_id);
    as_tenant(&app, &org.key, "GET", "/organizations", None).await;
    assert!(cache.exists(&bucket).await.unwrap(), "REST");
    cache.delete(&bucket).await.unwrap();
    let _ = heartbeat().await;
    assert!(cache.exists(&bucket).await.unwrap(), "gRPC");

    // Two calls a minute for the key.
    sqlx::query("UPDATE api_keys SET rate_limit = 2 WHERE organization_id = $1")
        .bind(&org.org_id)
        .execute(db.pool())
        .await
        .unwrap();
    // As a change through the API would. Other tests share this Redis.
    let cached = spooled_backend::models::api_key_lookup_hash(&org.key);
    cache.delete(&format!("api_key:{cached}")).await.unwrap();
    for _ in 0..2 {
        let (status, body) = as_tenant(&app, &org.key, "GET", "/organizations", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let answer = heartbeat().await.unwrap_err();
    assert_eq!(answer.code(), tonic::Code::ResourceExhausted, "{answer:?}");
}

/// With Redis down a server that refuses what it cannot count still takes what
/// brings in no new work: a worker's report on a job it holds, and Stripe's events.
#[tokio::test]
async fn reports_and_stripe_events_are_taken_while_redis_is_down() {
    use spooled_backend::cache::RedisCache;
    use spooled_backend::config::RedisSettings;
    use spooled_backend::grpc::proto::{self, queue_service_server::QueueService};
    use spooled_backend::outgoing_webhooks::service::OutgoingWebhookService;

    let db = TestDatabase::new().await;
    let stripe = MockServer::start().await;
    let with_redis = app(&db);
    let dead = RedisCache::connect_lazy(&RedisSettings {
        url: "redis://127.0.0.1:1/".to_string(),
        pool_size: 1,
    })
    .expect("a client");
    let mut closed = settings();
    closed.rate_limit.fail_closed_on_redis_error = true;
    let app = router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        Some(dead.clone()),
        Metrics::new(),
        closed,
    ));
    let org = seed_tenant(db.pool(), "enterprise").await;

    // Five jobs that a worker holds.
    let mut held = Vec::new();
    for _ in 0..5 {
        let job = json!({"queue_name": "held", "payload": {}});
        as_tenant(&with_redis, &org.key, "POST", "/jobs", Some(job)).await;
        let claim = json!({"queue_name": "held", "worker_id": "w1", "limit": 1});
        let (status, body) =
            as_tenant(&with_redis, &org.key, "POST", "/jobs/claim", Some(claim)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let job = &body["jobs"][0];
        held.push((
            job["id"].as_str().expect("a job").to_string(),
            job["lease_id"].as_str().expect("a lease").to_string(),
        ));
    }
    for (job, report) in [
        (0, "heartbeat"),
        (0, "complete"),
        (1, "fail"),
        (3, "release"),
    ] {
        let (id, lease) = &held[job];
        let uri = format!("/jobs/{id}/{report}");
        let body = json!({"worker_id": "w1", "lease_id": lease, "error": "no"});
        let (status, body) = as_tenant(&app, &org.key, "POST", &uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    let uri = "/workers/w1/heartbeat";
    let (status, body) = as_tenant(&app, &org.key, "POST", uri, Some(json!({}))).await;
    assert_ne!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    let event = subscription("sub_x", "cus_x", PRO, "active", 1);
    let (status, body) = deliver(&app, &stripe, "customer.subscription.updated", 1, event).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Everything else waits for Redis.
    let job = json!({"queue_name": "held", "payload": {}});
    let claim = json!({"queue_name": "held", "worker_id": "w1", "limit": 1});
    for (verb, uri, body) in [
        ("POST", "/jobs", Some(job)),
        ("POST", "/jobs/claim", Some(claim)),
        ("GET", "/jobs", None),
    ] {
        let (status, body) = as_tenant(&app, &org.key, verb, uri, body).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{uri}: {body}");
    }
    let (status, _) = as_admin(&app, &stripe, "GET", "", None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    let grpc = spooled_backend::grpc::services::QueueServiceImpl::new(
        Arc::clone(&db.pool),
        Arc::new(Metrics::new()),
        Some(dead),
        Arc::new(OutgoingWebhookService::new((*db.pool).clone(), 3, 4)),
        settings().queue,
        true,
        settings().worker,
    );
    fn signed<T>(key: &str, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request
            .metadata_mut()
            .insert("x-api-key", key.parse().unwrap());
        request
    }
    let done = proto::CompleteRequest {
        job_id: held[2].0.clone(),
        lease_id: held[2].1.clone(),
        worker_id: "w1".to_string(),
        ..Default::default()
    };
    grpc.complete(signed(&org.key, done))
        .await
        .expect("complete");
    let back = proto::ReleaseRequest {
        job_id: held[4].0.clone(),
        lease_id: held[4].1.clone(),
        worker_id: "w1".to_string(),
    };
    grpc.release(signed(&org.key, back)).await.expect("release");
    let new = proto::EnqueueRequest {
        queue_name: "held".to_string(),
        ..Default::default()
    };
    let refused = grpc.enqueue(signed(&org.key, new)).await.unwrap_err();
    assert_eq!(
        refused.code(),
        tonic::Code::ResourceExhausted,
        "{refused:?}"
    );
}

/// A plan allows more steps of its payload size than fit into 2 MB.
#[tokio::test]
async fn a_workflow_within_the_plan_is_not_too_large() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let org = seed_tenant(db.pool(), "pro").await;
    let text = "x".repeat(400 * 1024);
    let jobs: Vec<Value> = (0..6)
        .map(|n| json!({"key": format!("s{n}"), "queue_name": "big", "payload": {"text": text}}))
        .collect();
    let workflow = json!({"name": "large", "jobs": jobs});
    let (status, body) = as_tenant(&app, &org.key, "POST", "/workflows", Some(workflow)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Too large for its route, and valid JSON that does not fit: both say so.
    let job = json!({"queue_name": "big", "payload": {"text": "x".repeat(3 << 20)}});
    let (status, body) = as_tenant(&app, &org.key, "POST", "/jobs", Some(job)).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::PAYLOAD_TOO_LARGE, &json!("PAYLOAD_TOO_LARGE"))
    );
    let job = json!({"queue_name": "q", "payload": {}, "priority": 99_999_999_999_i64});
    let (status, body) = as_tenant(&app, &org.key, "POST", "/jobs", Some(job)).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::UNPROCESSABLE_ENTITY, &json!("VALIDATION_ERROR"))
    );
}
