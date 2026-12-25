#![cfg(feature = "docker-tests")]
//! What happens to the subscription a new one replaces: it ends, and Stripe
//! credits the rest of a period that was really paid, and only that. And which
//! payments are linked to an organization at all. Stripe is a local fake.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

use spooled_backend::api::handlers::billing::with_stripe_api_base;
use spooled_backend::api::{router, AppState};
use spooled_backend::config::Settings;
use spooled_backend::db::Database;
use spooled_backend::observability::Metrics;

use common::TestDatabase;

const ADMIN: &str = "replaced-subscription-admin-key";
const WEBHOOK_SECRET: &str = "whsec_replaced_subscription";
const STARTER: &str = "price_replaced_starter";
const PRO: &str = "price_replaced_pro";
const CUSTOMER: &str = "cus_1";

/// What Stripe knows, and what was done to it.
#[derive(Default)]
struct Books {
    /// Subscriptions with their latest invoice in full.
    subscriptions: HashMap<String, Value>,
    payment_intents: HashMap<String, Value>,
    /// Subscriptions whose unused time was credited.
    credited: Vec<String>,
    canceled: Vec<String>,
    /// Answers for requests whose method and path start with the first part.
    broken: Vec<(String, u16)>,
}

#[derive(Clone, Default)]
struct FakeStripe(Arc<Mutex<Books>>);

impl FakeStripe {
    async fn start() -> (MockServer, Self) {
        let (server, fake) = (MockServer::start().await, Self::default());
        Mock::given(any())
            .respond_with(fake.clone())
            .mount(&server)
            .await;
        (server, fake)
    }

    fn has(&self, subscription: Value) {
        let id = subscription["id"].as_str().unwrap().to_string();
        let mut books = self.0.lock().unwrap();
        let intent = format!("pi_{id}");
        books
            .payment_intents
            .insert(intent.clone(), payment_intent(&intent));
        books.subscriptions.insert(id, subscription);
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut Value, &mut Value)) {
        let mut books = self.0.lock().unwrap();
        let mut intent = books.payment_intents[&format!("pi_{id}")].clone();
        change(books.subscriptions.get_mut(id).unwrap(), &mut intent);
        books.payment_intents.insert(format!("pi_{id}"), intent);
    }

    fn credited(&self) -> Vec<String> {
        self.0.lock().unwrap().credited.clone()
    }

    fn canceled(&self) -> Vec<String> {
        self.0.lock().unwrap().canceled.clone()
    }
}

impl Respond for FakeStripe {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let mut books = self.0.lock().unwrap();
        let query: HashMap<String, String> = request.url.query_pairs().into_owned().collect();
        let asked = format!(
            "{} {}?{}",
            request.method,
            request.url.path(),
            request.url.query().unwrap_or("")
        );
        if let Some((_, status)) = books
            .broken
            .iter()
            .find(|(start, _)| asked.starts_with(start))
        {
            return ResponseTemplate::new(*status)
                .set_body_json(json!({"error": {"message": "broken"}}));
        }
        let missing = || {
            ResponseTemplate::new(404).set_body_json(json!({"error": {"code": "resource_missing"}}))
        };
        let expands = |what: &str| {
            query
                .iter()
                .any(|(k, v)| k.starts_with("expand") && v.starts_with(what))
        };
        if let Some(id) = request.url.path().strip_prefix("/v1/payment_intents/") {
            let Some(mut intent) = books.payment_intents.get(id).cloned() else {
                return missing();
            };
            if !expands("latest_charge") {
                intent["latest_charge"] = "ch_1".into();
            }
            return ResponseTemplate::new(200).set_body_json(intent);
        }
        let Some(id) = request
            .url
            .path()
            .strip_prefix("/v1/subscriptions/")
            .map(str::to_string)
        else {
            return ResponseTemplate::new(200).set_body_json(json!({}));
        };
        let Some(mut subscription) = books.subscriptions.get(&id).cloned() else {
            return missing();
        };
        if request.method.as_str() == "DELETE" {
            // Stripe ends a subscription once: after that it is not found.
            if subscription["status"] == "canceled" {
                return missing();
            }
            let is = |name: &str| query.get(name).is_some_and(|v| v == "true");
            if is("prorate") && is("invoice_now") {
                books.credited.push(id.clone());
            }
            books.canceled.push(id.clone());
            subscription["status"] = "canceled".into();
            books.subscriptions.insert(id, subscription.clone());
        }
        if !expands("latest_invoice") {
            subscription["latest_invoice"] = "in_1".into();
        }
        ResponseTemplate::new(200).set_body_json(subscription)
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// A subscription in the middle of a month that was paid by card.
fn paid_subscription(id: &str, price: &str, amount: i64, created: i64) -> Value {
    let (start, end) = (now() - 15 * 86400, now() + 15 * 86400);
    json!({
        "id": id,
        "customer": CUSTOMER,
        "status": "active",
        "created": created,
        "currency": "usd",
        "cancel_at_period_end": false,
        "pause_collection": null,
        "trial_end": null,
        "items": { "has_more": false, "data": [{
            "quantity": 1,
            "current_period_start": start,
            "current_period_end": end,
            "price": {
                "id": price, "unit_amount": amount, "currency": "usd", "billing_scheme": "per_unit",
                "recurring": { "usage_type": "licensed" }
            }
        }]},
        "latest_invoice": {
            "id": format!("in_{id}"),
            "customer": CUSTOMER,
            "status": "paid",
            "currency": "usd",
            "total": amount,
            "amount_paid": amount,
            "pre_payment_credit_notes_amount": 0,
            "post_payment_credit_notes_amount": 0,
            "lines": { "has_more": false, "data": [
                { "amount": amount, "quantity": 1, "period": { "start": start, "end": end } }
            ]},
            "payments": { "has_more": false, "data": [{
                "status": "paid",
                "amount_paid": amount,
                "payment": { "type": "payment_intent", "payment_intent": format!("pi_{id}") }
            }]}
        }
    })
}

fn payment_intent(id: &str) -> Value {
    json!({
        "id": id, "customer": CUSTOMER, "status": "succeeded", "amount_received": 5000,
        "latest_charge": {
            "id": "ch_1", "status": "succeeded", "paid": true, "amount_captured": 5000,
            "amount_refunded": 0, "refunded": false, "disputed": false
        }
    })
}

fn app(db: &TestDatabase) -> Router {
    let mut settings = Settings::load_for_testing();
    settings.registration.admin_api_key = Some(ADMIN.to_string());
    settings.stripe.secret_key = Some("sk_test_replaced".to_string());
    settings.stripe.webhook_secret = Some(WEBHOOK_SECRET.to_string());
    settings.stripe.starter_price_id = Some(STARTER.to_string());
    settings.stripe.pro_price_id = Some(PRO.to_string());
    router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        None,
        Metrics::new(),
        settings,
    ))
}

/// An organization with a verified address, on `subscription` if there is one.
async fn organization(pool: &PgPool, plan: &str, subscription: Option<&str>) -> String {
    let org = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at, \
                                    stripe_customer_id, stripe_subscription_id, stripe_subscription_status) \
         VALUES ($1, $1, $1, $2, $1 || '@example.com', NOW(), \
                 CASE WHEN $3::TEXT IS NOT NULL THEN $4 END, $3, CASE WHEN $3 IS NOT NULL THEN 'active' END)",
    )
    .bind(&org)
    .bind(plan)
    .bind(subscription)
    .bind(CUSTOMER)
    .execute(pool)
    .await
    .unwrap();
    org
}

async fn call(app: &Router, stripe: &MockServer, request: Request<Body>) -> (StatusCode, Value) {
    let res = with_stripe_api_base(stripe.uri(), app.clone().oneshot(request))
        .await
        .unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn as_admin(
    app: &Router,
    stripe: &MockServer,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("/api/v1/admin/organizations/{uri}"))
        .header("X-Admin-Key", ADMIN)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    call(app, stripe, request).await
}

fn event(kind: &str, object: Value) -> Value {
    json!({
        "id": format!("evt_{}", uuid::Uuid::new_v4().simple()),
        "type": kind,
        "created": now() - 60,
        "data": { "object": object }
    })
}

async fn deliver(app: &Router, stripe: &MockServer, event: &Value) -> (StatusCode, Value) {
    use hmac::{Hmac, KeyInit, Mac};
    let ts = now();
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(format!("{ts}.{event}").as_bytes());
    let signature = format!("t={ts},v1={}", hex::encode(mac.finalize().into_bytes()));
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/billing/webhook")
        .header("Content-Type", "application/json")
        .header("Stripe-Signature", signature)
        .body(Body::from(event.to_string()))
        .unwrap();
    call(app, stripe, request).await
}

fn checkout(org: &str, customer: &str, subscription: &str) -> Value {
    event(
        "checkout.session.completed",
        json!({
            "id": format!("cs_{subscription}"), "customer": customer, "subscription": subscription,
            "payment_status": "paid", "metadata": { "spooled_org_id": org }
        }),
    )
}

/// plan | customer | subscription | subscriptions still to be ended
async fn billing(pool: &PgPool, org: &str) -> String {
    sqlx::query_scalar(
        "SELECT concat_ws('|', plan_tier, COALESCE(stripe_customer_id, '-'), COALESCE(stripe_subscription_id, '-'), \
         array_to_string(stripe_superseded_subscription_ids, ',')) FROM organizations WHERE id = $1",
    )
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The organization is on Starter and buys Pro; `doubt` is what is wrong with
/// the Starter subscription in Stripe's books.
async fn upgrade(db: &TestDatabase, doubt: impl FnOnce(&mut Value, &mut Value)) -> FakeStripe {
    let app = app(db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "starter", Some("sub_old")).await;
    stripe.has(paid_subscription(
        "sub_old",
        STARTER,
        1000,
        now() - 15 * 86400,
    ));
    stripe.has(paid_subscription("sub_new", PRO, 5000, now() - 60));
    stripe.change("sub_old", doubt);
    let (status, body) = deliver(&app, &server, &checkout(&org, CUSTOMER, "sub_new")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_new|");
    assert_eq!(
        stripe.canceled(),
        ["sub_old"],
        "the old subscription goes on charging"
    );
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(&org)
        .execute(db.pool())
        .await
        .unwrap();
    stripe
}

#[tokio::test]
async fn the_unused_time_of_a_replaced_subscription_is_credited_once() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "starter", Some("sub_old")).await;
    stripe.has(paid_subscription(
        "sub_old",
        STARTER,
        1000,
        now() - 15 * 86400,
    ));
    stripe.has(paid_subscription("sub_new", PRO, 5000, now() - 60));

    let bought = checkout(&org, CUSTOMER, "sub_new");
    let (status, body) = deliver(&app, &server, &bought).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_new|");
    assert_eq!(stripe.credited(), ["sub_old"]);

    // The same event again, another event of the same checkout, and a server
    // that ended between Stripe's answer and its own note of it.
    deliver(&app, &server, &bought).await;
    sqlx::query(
        "UPDATE organizations SET stripe_superseded_subscription_ids = '{sub_old}' WHERE id = $1",
    )
    .bind(&org)
    .execute(db.pool())
    .await
    .unwrap();
    let (status, body) = deliver(&app, &server, &checkout(&org, CUSTOMER, "sub_new")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_new|");
    assert_eq!((stripe.credited().len(), stripe.canceled().len()), (1, 1));
    // The new subscription is untouched, and nothing was paid back.
    let asked = server.received_requests().await.unwrap();
    assert!(asked.iter().all(|r| !r.url.path().contains("refund")
        && (r.method.as_str() != "DELETE" || r.url.path().ends_with("/sub_old"))));
}

#[tokio::test]
async fn two_events_at_the_same_time_credit_once() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "starter", Some("sub_old")).await;
    stripe.has(paid_subscription(
        "sub_old",
        STARTER,
        1000,
        now() - 15 * 86400,
    ));
    stripe.has(paid_subscription("sub_new", PRO, 5000, now() - 60));
    let events: Vec<Value> = (0..4)
        .map(|_| checkout(&org, CUSTOMER, "sub_new"))
        .collect();
    futures::future::join_all(events.iter().map(|e| deliver(&app, &server, e))).await;
    let (status, body) = deliver(&app, &server, &checkout(&org, CUSTOMER, "sub_new")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_new|");
    assert_eq!(stripe.credited(), ["sub_old"]);
}

type Doubt = (&'static str, fn(&mut Value, &mut Value));

/// Whatever is not certainly a period the customer paid for is not credited, and
/// the plan changes all the same.
#[tokio::test]
async fn nothing_is_credited_for_a_period_that_was_not_paid() {
    let db = TestDatabase::new().await;
    assert_eq!(
        upgrade(&db, |_, _| {}).await.credited(),
        ["sub_old"],
        "the plain case"
    );
    let doubts: Vec<Doubt> = vec![
        ("an open invoice", |s, _| {
            s["latest_invoice"]["status"] = "open".into()
        }),
        ("a void invoice", |s, _| {
            s["latest_invoice"]["status"] = "void".into()
        }),
        ("an uncollectible invoice", |s, _| {
            s["latest_invoice"]["status"] = "uncollectible".into()
        }),
        ("a draft invoice", |s, _| {
            s["latest_invoice"]["status"] = "draft".into()
        }),
        ("no invoice", |s, _| s["latest_invoice"] = Value::Null),
        ("an invoice that was not expanded", |s, _| {
            s["latest_invoice"] = "in_1".into()
        }),
        ("an invoice of zero", |s, _| {
            s["latest_invoice"]["total"] = 0.into();
            s["latest_invoice"]["amount_paid"] = 0.into();
        }),
        ("paid from the balance", |s, _| {
            s["latest_invoice"]["amount_paid"] = 0.into()
        }),
        ("half paid from the balance", |s, _| {
            s["latest_invoice"]["amount_paid"] = 500.into()
        }),
        ("a first month at half the price", |s, _| {
            s["latest_invoice"]["total"] = 500.into();
            s["latest_invoice"]["amount_paid"] = 500.into();
        }),
        ("a price that went up without a payment", |s, _| {
            s["items"]["data"][0]["price"]["unit_amount"] = 5000.into()
        }),
        ("two seats after one was paid", |s, _| {
            s["items"]["data"][0]["quantity"] = 2.into()
        }),
        ("the invoice of the month before", |s, _| {
            s["latest_invoice"]["lines"]["data"][0]["period"]["end"] = (now() - 86400).into()
        }),
        ("a period that is over", |s, _| {
            s["items"]["data"][0]["current_period_end"] = (now() - 5).into();
            s["latest_invoice"]["lines"]["data"][0]["period"]["end"] = (now() - 5).into();
        }),
        ("an invoice with more lines", |s, _| {
            let line = s["latest_invoice"]["lines"]["data"][0].clone();
            s["latest_invoice"]["lines"]["data"]
                .as_array_mut()
                .unwrap()
                .push(line);
        }),
        ("a second item", |s, _| {
            let item = s["items"]["data"][0].clone();
            s["items"]["data"].as_array_mut().unwrap().push(item);
        }),
        ("a metered price", |s, _| {
            s["items"]["data"][0]["price"]["recurring"]["usage_type"] = "metered".into()
        }),
        ("a credit note", |s, _| {
            s["latest_invoice"]["post_payment_credit_notes_amount"] = 1000.into()
        }),
        ("another currency", |s, _| {
            s["latest_invoice"]["currency"] = "eur".into()
        }),
        ("a trial", |s, _| s["status"] = "trialing".into()),
        ("a trial that goes on", |s, _| {
            s["trial_end"] = (now() + 86400).into()
        }),
        ("past due", |s, _| s["status"] = "past_due".into()),
        ("unpaid", |s, _| s["status"] = "unpaid".into()),
        ("collection paused", |s, _| {
            s["pause_collection"] = json!({"behavior": "void"})
        }),
        ("another customer", |s, _| s["customer"] = "cus_2".into()),
        ("marked as paid by hand", |s, _| {
            s["latest_invoice"]["payments"]["data"][0]["payment"] =
                json!({"type": "out_of_band_payment"})
        }),
        ("no payment", |s, _| {
            s["latest_invoice"]["payments"]["data"] = json!([])
        }),
        ("no list of payments", |s, _| {
            s["latest_invoice"]["payments"] = Value::Null
        }),
        ("a full refund", |_, p| {
            p["latest_charge"]["refunded"] = true.into();
            p["latest_charge"]["amount_refunded"] = 1000.into();
        }),
        ("a partial refund", |_, p| {
            p["latest_charge"]["amount_refunded"] = 1.into()
        }),
        ("a dispute", |_, p| {
            p["latest_charge"]["disputed"] = true.into()
        }),
        ("a payment on its way", |_, p| {
            p["status"] = "processing".into()
        }),
        ("a charge without its state", |_, p| {
            p["latest_charge"] = json!({"id": "ch_1"})
        }),
    ];
    for (doubt, change) in doubts {
        assert!(
            upgrade(&db, change).await.credited().is_empty(),
            "{doubt} was credited"
        );
    }
}

#[tokio::test]
async fn a_customer_that_differs_gets_no_credit() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "starter", Some("sub_old")).await;
    stripe.has(paid_subscription(
        "sub_old",
        STARTER,
        1000,
        now() - 15 * 86400,
    ));
    let mut new = paid_subscription("sub_new", PRO, 5000, now() - 60);
    new["customer"] = "cus_other".into();
    stripe.has(new);
    let (status, body) = deliver(&app, &server, &checkout(&org, "cus_other", "sub_new")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_other|sub_new|");
    assert_eq!(
        (stripe.credited().len(), stripe.canceled()),
        (0, vec!["sub_old".to_string()])
    );
}

#[tokio::test]
async fn trouble_with_the_credit_never_stops_the_change_of_the_plan() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    for (trouble, status) in [
        ("GET /v1/subscriptions/sub_old", 500),
        ("GET /v1/subscriptions/sub_old", 404),
        ("GET /v1/payment_intents/", 500),
        ("GET /v1/payment_intents/", 403),
        ("DELETE /v1/subscriptions/sub_old?prorate", 400),
        ("DELETE /v1/subscriptions/sub_old?prorate", 500),
    ] {
        let (server, stripe) = FakeStripe::start().await;
        let org = organization(db.pool(), "starter", Some("sub_old")).await;
        stripe.has(paid_subscription(
            "sub_old",
            STARTER,
            1000,
            now() - 15 * 86400,
        ));
        stripe.has(paid_subscription("sub_new", PRO, 5000, now() - 60));
        stripe
            .0
            .lock()
            .unwrap()
            .broken
            .push((trouble.to_string(), status));
        let (answer, body) = deliver(&app, &server, &checkout(&org, CUSTOMER, "sub_new")).await;
        assert_eq!(answer, StatusCode::OK, "{trouble} {status}: {body}");
        assert_eq!(
            billing(db.pool(), &org).await,
            "pro|cus_1|sub_new|",
            "{trouble} {status}"
        );
        assert_eq!(stripe.canceled(), ["sub_old"], "{trouble} {status}");
        assert!(stripe.credited().is_empty(), "{trouble} {status}");
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(&org)
            .execute(db.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn deleting_an_organization_credits_nothing() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "starter", Some("sub_old")).await;
    stripe.has(paid_subscription(
        "sub_old",
        STARTER,
        1000,
        now() - 15 * 86400,
    ));
    stripe.has(paid_subscription(
        "sub_older",
        STARTER,
        1000,
        now() - 15 * 86400,
    ));
    sqlx::query(
        "UPDATE organizations SET stripe_superseded_subscription_ids = '{sub_older}' WHERE id = $1",
    )
    .bind(&org)
    .execute(db.pool())
    .await
    .unwrap();
    let (status, body) = as_admin(
        &app,
        &server,
        "DELETE",
        &format!("{org}?hard_delete=true"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!((stripe.credited().len(), stripe.canceled().len()), (0, 2));
}

/// The metadata of a Payment Link is set in Stripe and copied to its sessions; a
/// visitor can change neither.
#[tokio::test]
async fn a_payment_link_made_for_an_organization_links_like_a_checkout() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "free", None).await;
    stripe.has(paid_subscription("sub_link", PRO, 5000, now() - 60));
    let mut paid = checkout(&org, CUSTOMER, "sub_link");
    paid["data"]["object"]["payment_link"] = "plink_1".into();
    paid["data"]["object"]["client_reference_id"] = "somebody-else".into();
    let (status, body) = deliver(&app, &server, &paid).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_link|");
}

#[tokio::test]
async fn a_payment_that_names_no_organization_changes_nothing() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "free", None).await;
    stripe.has(paid_subscription("sub_stranger", PRO, 5000, now() - 60));
    // The id of the organization in the address of the link, and its login address.
    for reference in [json!(org), Value::Null] {
        let paid = event(
            "checkout.session.completed",
            json!({
                "id": "cs_stranger", "customer": CUSTOMER, "subscription": "sub_stranger",
                "payment_status": "paid", "client_reference_id": reference,
                "customer_details": { "email": format!("{org}@example.com") }, "metadata": {}
            }),
        );
        let (status, body) = deliver(&app, &server, &paid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(billing(db.pool(), &org).await, "free|-|-|");
    }
    assert!(stripe.canceled().is_empty());
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "Stripe was asked for nothing"
    );

    // The operator links it by hand.
    let by_hand = json!({"stripe_customer_id": CUSTOMER, "stripe_subscription_id": "sub_stranger"});
    let (status, body) = as_admin(&app, &server, "PATCH", &org, by_hand).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_stranger|");
}

/// A bank debit settles days after the purchase. What was bought last wins, not
/// what was paid last.
#[tokio::test]
async fn a_debit_that_settles_late_replaces_only_an_older_purchase() {
    const DAY: i64 = 86_400;
    for debit_is_newer in [false, true] {
        let db = TestDatabase::new().await;
        let app = app(&db);
        let (server, stripe) = FakeStripe::start().await;
        let org = organization(db.pool(), "free", None).await;
        let (debit_at, card_at) = if debit_is_newer {
            (now() - 4 * DAY, now() - 5 * DAY)
        } else {
            (now() - 5 * DAY, now() - 4 * DAY)
        };
        let mut debit = paid_subscription("sub_debit", STARTER, 1000, debit_at);
        debit["customer"] = "cus_debit".into();
        stripe.has(debit);
        let mut card = paid_subscription("sub_card", PRO, 5000, card_at);
        card["customer"] = "cus_card".into();
        stripe.has(card);

        let mut unpaid = checkout(&org, "cus_debit", "sub_debit");
        unpaid["created"] = debit_at.into();
        unpaid["data"]["object"]["payment_status"] = "unpaid".into();
        let mut paid = checkout(&org, "cus_card", "sub_card");
        paid["created"] = card_at.into();
        let mut purchases = [(debit_at, unpaid), (card_at, paid)];
        purchases.sort_by_key(|(at, _)| *at);
        for (_, purchase) in &purchases {
            let (status, body) = deliver(&app, &server, purchase).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        assert_eq!(billing(db.pool(), &org).await, "pro|cus_card|sub_card|");

        let mut settled = checkout(&org, "cus_debit", "sub_debit");
        settled["type"] = "checkout.session.async_payment_succeeded".into();
        let (status, body) = deliver(&app, &server, &settled).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (expected, canceled) = if debit_is_newer {
            ("starter|cus_debit|sub_debit|", "sub_card")
        } else {
            ("pro|cus_card|sub_card|", "sub_debit")
        };
        assert_eq!(billing(db.pool(), &org).await, expected);
        assert_eq!(stripe.canceled(), [canceled]);
    }
}

/// How the first invoice of a purchase by bank debit stands.
fn debit(id: &str, status: &str, invoice: &str) -> Value {
    let mut subscription = paid_subscription(id, PRO, 5000, now() - 4 * 86_400);
    subscription["status"] = status.into();
    subscription["latest_invoice"]["status"] = invoice.into();
    subscription
}

fn debit_failed(org: &str, subscription: &str) -> Value {
    let mut failed = checkout(org, CUSTOMER, subscription);
    failed["type"] = "checkout.session.async_payment_failed".into();
    failed["data"]["object"]["payment_status"] = "unpaid".into();
    failed["data"]["object"]["invoice"] = format!("in_{subscription}").into();
    failed
}

/// An organization that had a subscription before and is on none now.
async fn returning(pool: &PgPool) -> String {
    let org = organization(pool, "free", None).await;
    sqlx::query("UPDATE organizations SET stripe_customer_id = $2 WHERE id = $1")
        .bind(&org)
        .bind(CUSTOMER)
        .execute(pool)
        .await
        .unwrap();
    org
}

/// What Stripe reports of the subscription, dated `ago` seconds back.
fn reported(subscription: &Value, status: &str, ago: i64) -> Value {
    let mut subscription = subscription.clone();
    subscription["status"] = status.into();
    subscription["latest_invoice"] = "in_1".into();
    let mut report = event("customer.subscription.updated", subscription);
    report["created"] = (now() - ago).into();
    report
}

/// A returning customer has the plan before the debit arrives. When it fails, they
/// lose the plan and the subscription, whichever event comes first.
#[tokio::test]
async fn a_failed_first_debit_ends_the_plan_and_the_subscription() {
    for (status, failure_first) in [
        ("past_due", false),
        ("active", false),
        ("past_due", true),
        ("active", true),
    ] {
        let db = TestDatabase::new().await;
        let app = app(&db);
        let (server, stripe) = FakeStripe::start().await;
        let org = returning(db.pool()).await;
        let bought = debit("sub_debit", status, "open");
        stripe.has(bought.clone());

        let begun = reported(&bought, "active", 300);
        let (code, body) = deliver(&app, &server, &begun).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_debit|");

        let mut events = vec![
            reported(&bought, "past_due", 30),
            debit_failed(&org, "sub_debit"),
        ];
        if failure_first {
            events.reverse();
        }
        for event in &events {
            let (code, body) = deliver(&app, &server, event).await;
            assert_eq!(code, StatusCode::OK, "{body}");
        }
        assert_eq!(
            billing(db.pool(), &org).await,
            "free|cus_1|-|",
            "{status}, failure first: {failure_first}"
        );
        assert_eq!(stripe.canceled(), ["sub_debit"]);
        assert!(stripe.credited().is_empty(), "nothing was paid");

        // Nothing from before the end brings the plan back, and the customer can buy again.
        deliver(&app, &server, &reported(&bought, "past_due", 0)).await;
        assert_eq!(billing(db.pool(), &org).await, "free|cus_1|-|");
        stripe.has(paid_subscription("sub_card", PRO, 5000, now()));
        let (code, body) = deliver(&app, &server, &checkout(&org, CUSTOMER, "sub_card")).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_card|");
    }
}

/// The failure is reported before anything else of the subscription.
#[tokio::test]
async fn a_failed_first_debit_that_is_reported_first_gives_no_plan() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = returning(db.pool()).await;
    let bought = debit("sub_debit", "past_due", "open");
    stripe.has(bought.clone());
    for event in [
        debit_failed(&org, "sub_debit"),
        reported(&bought, "active", 300),
        reported(&bought, "past_due", 30),
    ] {
        let (code, body) = deliver(&app, &server, &event).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(billing(db.pool(), &org).await, "free|cus_1|-|");
    }
    assert_eq!(stripe.canceled(), ["sub_debit"]);
}

/// The news of the failure can be old: whoever has paid since keeps everything.
#[tokio::test]
async fn a_failed_first_debit_that_was_paid_since_changes_nothing() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    for (status, invoice) in [("active", "paid"), ("past_due", "paid"), ("active", "void")] {
        let (server, stripe) = FakeStripe::start().await;
        let org = organization(db.pool(), "pro", Some("sub_debit")).await;
        stripe.has(debit("sub_debit", status, invoice));
        let (code, body) = deliver(&app, &server, &debit_failed(&org, "sub_debit")).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_debit|");
        assert!(stripe.canceled().is_empty(), "{status}, {invoice}");

        // Nor when another invoice than the first one is open.
        stripe.has(debit("sub_debit", "past_due", "open"));
        let mut failed = debit_failed(&org, "sub_debit");
        failed["data"]["object"]["invoice"] = "in_first".into();
        deliver(&app, &server, &failed).await;
        assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_debit|");
        assert!(stripe.canceled().is_empty());
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(&org)
            .execute(db.pool())
            .await
            .unwrap();
    }
}

/// An organization on Starter tried to buy Pro by bank debit: it stays on Starter,
/// and only the purchase that failed ends.
#[tokio::test]
async fn a_failed_first_debit_leaves_another_subscription_alone() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "starter", Some("sub_old")).await;
    stripe.has(paid_subscription(
        "sub_old",
        STARTER,
        1000,
        now() - 15 * 86_400,
    ));
    stripe.has(debit("sub_debit", "past_due", "open"));
    let (code, body) = deliver(&app, &server, &debit_failed(&org, "sub_debit")).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "starter|cus_1|sub_old|");
    assert_eq!(stripe.canceled(), ["sub_debit"]);

    // Of an organization that is not here, nothing is touched: another install on the
    // same Stripe account hears of it too.
    stripe.has(debit("sub_foreign", "past_due", "open"));
    let mut foreign = debit_failed("somebody-else", "sub_foreign");
    foreign["data"]["object"]["customer"] = "cus_foreign".into();
    let (code, body) = deliver(&app, &server, &foreign).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(stripe.canceled(), ["sub_debit"]);
}

/// Stripe cannot cancel right now: nothing changes here, and the repeated event does it.
#[tokio::test]
async fn a_failed_first_debit_is_repeated_until_the_subscription_has_ended() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "pro", Some("sub_debit")).await;
    stripe.has(debit("sub_debit", "past_due", "open"));
    let failed = debit_failed(&org, "sub_debit");
    for request in ["GET /v1/subscriptions/", "DELETE /v1/subscriptions/"] {
        stripe.0.lock().unwrap().broken = vec![(request.to_string(), 500)];
        let (code, _) = deliver(&app, &server, &failed).await;
        assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{request}");
        assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|sub_debit|");
    }
    stripe.0.lock().unwrap().broken.clear();
    let (code, body) = deliver(&app, &server, &failed).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "free|cus_1|-|");
    assert_eq!(stripe.canceled(), ["sub_debit"]);
}

/// A plan that an operator set stays when a debit fails.
#[tokio::test]
async fn a_failed_first_debit_keeps_the_plan_an_operator_set() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "pro", Some("sub_debit")).await;
    stripe.has(debit("sub_debit", "active", "open"));
    let (code, body) = as_admin(
        &app,
        &server,
        "PATCH",
        &org,
        json!({"plan_tier": "enterprise"}),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let (code, body) = deliver(&app, &server, &debit_failed(&org, "sub_debit")).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "enterprise|cus_1|-|");
    assert_eq!(stripe.canceled(), ["sub_debit"]);
}

/// An attempt that gave no plan takes none away, but its subscription ends as well.
#[tokio::test]
async fn a_failed_first_debit_of_an_unpaid_attempt_keeps_a_given_plan() {
    let db = TestDatabase::new().await;
    let app = app(&db);
    let (server, stripe) = FakeStripe::start().await;
    let org = organization(db.pool(), "pro", Some("sub_debit")).await;
    sqlx::query("UPDATE organizations SET stripe_subscription_status = 'incomplete' WHERE id = $1")
        .bind(&org)
        .execute(db.pool())
        .await
        .unwrap();
    stripe.has(debit("sub_debit", "incomplete", "open"));
    let (code, body) = deliver(&app, &server, &debit_failed(&org, "sub_debit")).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(billing(db.pool(), &org).await, "pro|cus_1|-|");
    assert_eq!(stripe.canceled(), ["sub_debit"]);
}
