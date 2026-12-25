#![cfg(feature = "docker-tests")]
//! Signing in and staying signed in: email codes, API keys, sessions and the
//! limits around them. What one caller does must not keep another one out.
//!
//! Unless a test says otherwise there is no Redis, and requests go to two
//! servers that share only the database.

mod common;

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tower::ServiceExt;

use spooled_backend::api::{router, AppState};
use spooled_backend::cache::RedisCache;
use spooled_backend::config::{RedisSettings, Settings};
use spooled_backend::db::Database;
use spooled_backend::observability::Metrics;

use common::{TestDatabase, TestRedis};

const START: &str = "/api/v1/auth/email/start";
const VERIFY: &str = "/api/v1/auth/email/verify";
const CONFIRM: &str = "/api/v1/organizations/billing-email/verification";
const CONFIRM_CODE: &str = "/api/v1/organizations/billing-email/verify";

/// A server behind a proxy that names the client in `CF-Connecting-IP`.
fn settings() -> Settings {
    let mut settings = Settings::load_for_testing();
    settings.trusted_proxy.client_ip_header = Some("CF-Connecting-IP".to_string());
    settings
}

fn server_with(db: &TestDatabase, cache: Option<RedisCache>, settings: Settings) -> Router {
    router(AppState::new(
        Database::from_pool(Arc::clone(&db.pool)),
        cache,
        Metrics::new(),
        settings,
    ))
}

fn server(db: &TestDatabase) -> Router {
    server_with(db, None, settings())
}

async fn redis() -> (RedisCache, TestRedis) {
    let redis = TestRedis::new().await;
    let cache = RedisCache::connect(&RedisSettings {
        url: redis.url.clone(),
        pool_size: 4,
    })
    .await
    .expect("connect redis");
    (cache, redis)
}

/// A client address no other test uses.
fn network() -> String {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let id = uuid::Uuid::new_v4().as_u128() as u16;
    let host = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("2001:db8:{id:x}:{host:x}::1")
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    peer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    if let Some(peer) = peer {
        let peer: IpAddr = peer.parse().unwrap();
        req = req.extension(ConnectInfo(SocketAddr::new(peer, 40000)));
    }
    let req = match body {
        Some(b) => req
            .header("Content-Type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => req.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.expect("request");
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
    (status, headers, json)
}

/// `POST` from a client address.
async fn from(app: &Router, client: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let headers = [("CF-Connecting-IP", client)];
    let (status, _, body) = send(app, "POST", uri, &headers, None, Some(body)).await;
    (status, body)
}

/// A request with an API key or an access token.
async fn with_key(
    app: &Router,
    key: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let auth = format!("Bearer {key}");
    let client = network();
    let headers = [
        ("Authorization", auth.as_str()),
        ("CF-Connecting-IP", client.as_str()),
    ];
    let (status, _, body) = send(app, method, uri, &headers, None, body).await;
    (status, body)
}

fn retry_after(headers: &HeaderMap) -> u64 {
    headers
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("Retry-After header")
}

struct Tenant {
    org_id: String,
    key: String,
    key_id: String,
    email: String,
}

/// An organization with a confirmed address and an unrestricted key.
async fn tenant(db: &TestDatabase) -> Tenant {
    let org_id = uuid::Uuid::new_v4().to_string();
    let slug = format!("in-{}", &org_id[..8]);
    let email = format!("{slug}@example.com");
    sqlx::query(
        "INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at, settings) \
         VALUES ($1, $2, $2, 'free', $3, NOW(), '{\"webhook_token\": \"whk_seeded\"}'::JSONB)",
    )
    .bind(&org_id)
    .bind(&slug)
    .bind(&email)
    .execute(db.pool())
    .await
    .expect("seed org");
    let (key, key_id) = api_key(db, &org_id, &["*"], false).await;
    Tenant {
        org_id,
        key,
        key_id,
        email,
    }
}

async fn api_key(
    db: &TestDatabase,
    org_id: &str,
    queues: &[&str],
    is_system: bool,
) -> (String, String) {
    let key = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, lookup_hash, name, queues, is_active, is_system, created_at) \
         VALUES ($1, $2, $3, $4, $5, 'first name', $6, TRUE, $7, NOW())",
    )
    .bind(&id)
    .bind(org_id)
    .bind(bcrypt::hash(&key, 4).expect("hash key"))
    .bind(key.chars().take(8).collect::<String>())
    .bind(spooled_backend::models::api_key_lookup_hash(&key))
    .bind(queues.iter().map(|q| q.to_string()).collect::<Vec<_>>())
    .bind(is_system)
    .execute(db.pool())
    .await
    .expect("seed key");
    (key, id)
}

/// The code in the newest mail to `email`.
async fn newest_code(db: &TestDatabase, email: &str) -> String {
    let code: String = sqlx::query_scalar(
        "SELECT code FROM email_login_codes WHERE email = $1 AND code NOT LIKE 'signup:%' \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(email)
    .fetch_one(db.pool())
    .await
    .expect("a code");
    code.trim_start_matches("verify:").to_string()
}

async fn live_codes(db: &TestDatabase, email: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_login_codes WHERE email = $1 AND used_at IS NULL \
         AND expires_at > NOW() AND code NOT LIKE 'signup:%'",
    )
    .bind(email)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

fn wrong(code: &str) -> &'static str {
    if code == "000000" {
        "111111"
    } else {
        "000000"
    }
}

/// `count` wrong codes for `email` from `client`; the statuses.
async fn guess(
    app: &Router,
    client: &str,
    email: &str,
    code: &str,
    count: usize,
) -> Vec<StatusCode> {
    let mut statuses = Vec::new();
    for _ in 0..count {
        let body = json!({"email": email, "code": wrong(code)});
        statuses.push(from(app, client, VERIFY, body).await.0);
    }
    statuses
}

// ---------------------------------------------------------------------------
// Email sign-in
// ---------------------------------------------------------------------------

/// Strangers on several networks ask for codes and type wrong ones, and other
/// organizations enter the address as theirs. The owner, from a network that was
/// never seen before, still gets a code and signs in with it.
async fn the_owner_signs_in_while_strangers_try(cache: Option<RedisCache>) {
    let db = TestDatabase::new().await;
    let servers = [
        server_with(&db, cache.clone(), settings()),
        server_with(&db, cache, settings()),
    ];
    let owner = tenant(&db).await;

    for round in 0..8 {
        let app = &servers[round % 2];
        let stranger = network();
        for _ in 0..3 {
            from(app, &stranger, START, json!({"email": owner.email})).await;
        }
        let code = newest_code(&db, &owner.email).await;
        guess(app, &stranger, &owner.email, &code, 6).await;

        let other = tenant(&db).await;
        let uri = format!("/api/v1/organizations/{}", other.org_id);
        let body = json!({"billing_email": owner.email});
        let (status, answer) = with_key(app, &other.key, "PUT", &uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        with_key(app, &other.key, "POST", CONFIRM, None).await;
    }

    // Also after the codes of the strangers have run out.
    for minutes_later in [0, 15] {
        sqlx::query(
            "UPDATE email_login_codes SET expires_at = expires_at - make_interval(mins => $1), \
             created_at = created_at - make_interval(mins => $1)",
        )
        .bind(minutes_later)
        .execute(db.pool())
        .await
        .unwrap();

        let home = network();
        let (status, body) = from(&servers[0], &home, START, json!({"email": owner.email})).await;
        assert_eq!(status, StatusCode::OK, "asking for a code: {body}");
        let code: String = sqlx::query_scalar(
            "SELECT code FROM email_login_codes WHERE email = $1 AND used_at IS NULL \
             AND expires_at > NOW() AND code NOT LIKE '%:%' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&owner.email)
        .fetch_one(db.pool())
        .await
        .unwrap();
        let body = json!({"email": owner.email, "code": code});
        let (status, body) = from(&servers[1], &home, VERIFY, body).await;
        assert_eq!(status, StatusCode::OK, "using the code: {body}");
        assert_eq!(body["type"], "login", "{body}");
    }
}

#[tokio::test]
async fn the_owner_signs_in_whatever_strangers_do() {
    the_owner_signs_in_while_strangers_try(None).await;
}

#[tokio::test]
async fn the_owner_signs_in_whatever_strangers_do_with_redis() {
    let (cache, _redis) = redis().await;
    the_owner_signs_in_while_strangers_try(Some(cache)).await;
}

/// The code somebody already has stays the valid one when a code is asked for
/// again, by anyone and on any server.
#[tokio::test]
async fn one_code_is_valid_at_a_time() {
    let db = TestDatabase::new().await;
    let servers = [server(&db), server(&db)];
    let owner = tenant(&db).await;
    let home = network();

    let body = json!({"email": owner.email});
    let (status, answer) = from(&servers[0], &home, START, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let code = newest_code(&db, &owner.email).await;

    let mut asks = Vec::new();
    for i in 0..6 {
        let (app, body, stranger) = (servers[i % 2].clone(), body.clone(), network());
        asks.push(tokio::spawn(async move {
            from(&app, &stranger, START, body).await
        }));
    }
    for ask in asks {
        let (status, answer) = ask.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{answer}");
    }
    assert_eq!(live_codes(&db, &owner.email).await, 1, "valid codes");
    assert_eq!(newest_code(&db, &owner.email).await, code, "the same code");

    let body = json!({"email": owner.email, "code": code});
    let (status, answer) = from(&servers[1], &home, VERIFY, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, answer) = from(&servers[0], &home, VERIFY, body).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a code works once: {answer}"
    );
}

/// Asking again shortly before a code runs out gives it time again.
#[tokio::test]
async fn a_code_that_is_sent_again_is_valid_again() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let home = network();
    let body = json!({"email": owner.email});
    from(&app, &home, START, body.clone()).await;
    let first = newest_code(&db, &owner.email).await;

    let age = |minutes: i32| {
        sqlx::query(
            "UPDATE email_login_codes SET expires_at = NOW() + INTERVAL '1 minute', \
             created_at = NOW() - make_interval(mins => $1)",
        )
        .bind(minutes)
    };
    age(9).execute(db.pool()).await.unwrap();
    let (status, answer) = from(&app, &home, START, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(newest_code(&db, &owner.email).await, first);
    let left: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM MAX(expires_at) - NOW())::FLOAT8 FROM email_login_codes",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(left > 540.0, "{left} seconds left");

    // Not without an end: an old one is replaced.
    age(59).execute(db.pool()).await.unwrap();
    let (status, answer) = from(&app, &home, START, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(live_codes(&db, &owner.email).await, 1, "valid codes");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM email_login_codes")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 2, "a new code");
}

/// Wrong tries belong to the network that made them. Whoever has used them up
/// gets new ones with the next mail, a limited number of times.
#[tokio::test]
async fn wrong_tries_count_for_the_network_that_made_them() {
    let db = TestDatabase::new().await;
    let servers = [server(&db), server(&db)];
    let owner = tenant(&db).await;
    let (home, stranger) = (network(), network());
    let ask = json!({"email": owner.email});
    from(&servers[0], &home, START, ask.clone()).await;
    let code = newest_code(&db, &owner.email).await;
    let right = json!({"email": owner.email, "code": code});

    let mut statuses = guess(&servers[0], &stranger, &owner.email, &code, 3).await;
    statuses.extend(guess(&servers[1], &stranger, &owner.email, &code, 2).await);
    assert_eq!(statuses, vec![StatusCode::UNAUTHORIZED; 5]);
    let headers = [("CF-Connecting-IP", stranger.as_str())];
    let (status, headers, body) = send(
        &servers[0],
        "POST",
        VERIFY,
        &headers,
        None,
        Some(right.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "RATE_LIMIT_EXCEEDED", "{body}");
    assert!((1..=600).contains(&retry_after(&headers)), "{headers:?}");

    // A new mail gives five more, and then it is enough for an hour.
    let (status, body) = from(&servers[0], &stranger, START, ask.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let statuses = guess(&servers[1], &stranger, &owner.email, &code, 5).await;
    assert_eq!(statuses, vec![StatusCode::UNAUTHORIZED; 5]);
    from(&servers[0], &stranger, START, ask).await;
    let (status, body) = from(&servers[0], &stranger, VERIFY, right.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");

    let (status, body) = from(&servers[1], &home, VERIFY, right).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// However many networks somebody has, an address gets a limited number of
/// wrong tries an hour. A network that has signed in with it keeps its own.
#[tokio::test]
async fn guessing_from_many_networks_ends() {
    let db = TestDatabase::new().await;
    let servers = [server(&db), server(&db)];
    let owner = tenant(&db).await;
    let home = network();
    let ask = json!({"email": owner.email});
    from(&servers[0], &home, START, ask.clone()).await;
    let code = newest_code(&db, &owner.email).await;
    let body = json!({"email": owner.email, "code": code});
    let (status, answer) = from(&servers[0], &home, VERIFY, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    let (status, answer) = from(&servers[1], &home, START, ask.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let code = newest_code(&db, &owner.email).await;
    let mut compared = 0;
    for round in 0..80 {
        let statuses = guess(&servers[round % 2], &network(), &owner.email, &code, 3).await;
        compared += statuses
            .iter()
            .filter(|s| **s == StatusCode::UNAUTHORIZED)
            .count();
    }
    assert_eq!(compared, 120, "wrong codes that were compared");

    let body = json!({"email": owner.email, "code": code});
    let (status, answer) = from(&servers[0], &network(), VERIFY, body.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    let (status, answer) = from(&servers[0], &home, VERIFY, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

/// The limits per hour alone left a patient guesser almost 3000 tries a day.
#[tokio::test]
async fn guessing_for_a_day_ends() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let ask = json!({"email": owner.email});
    let mut compared = 0;
    for _ in 0..4 {
        let (status, answer) = from(&app, &network(), START, ask.clone()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let code = newest_code(&db, &owner.email).await;
        for _ in 0..61 {
            let statuses = guess(&app, &network(), &owner.email, &code, 2).await;
            compared += statuses
                .iter()
                .filter(|s| **s == StatusCode::UNAUTHORIZED)
                .count();
        }
        // An hour later, with a new code.
        sqlx::raw_sql(
            "UPDATE sign_in_counts SET resets_at = resets_at - INTERVAL '61 minutes'; \
             UPDATE email_login_codes SET expires_at = expires_at - INTERVAL '61 minutes', \
                                          created_at = created_at - INTERVAL '61 minutes'",
        )
        .execute(db.pool())
        .await
        .unwrap();
    }
    assert_eq!(compared, 300, "wrong codes that were compared in a day");
}

/// A code has a limited number of wrong tries of its own, also when it is asked
/// for again and again. The next one can be used at once.
#[tokio::test]
async fn a_code_that_was_guessed_at_too_often_is_replaced() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let ask = json!({"email": owner.email});
    from(&app, &network(), START, ask.clone()).await;
    let first = newest_code(&db, &owner.email).await;
    for _ in 0..60 {
        let statuses = guess(&app, &network(), &owner.email, &first, 2).await;
        assert_eq!(statuses, vec![StatusCode::UNAUTHORIZED; 2]);
    }
    // The hour of the address is over, the code is still the same.
    sqlx::query("DELETE FROM sign_in_counts WHERE bucket LIKE 'try-address:%'")
        .execute(db.pool())
        .await
        .unwrap();
    let body = json!({"email": owner.email, "code": first});
    let (status, answer) = from(&app, &network(), VERIFY, body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");

    let home = network();
    from(&app, &home, START, ask).await;
    assert_eq!(live_codes(&db, &owner.email).await, 1, "valid codes");
    let body = json!({"email": owner.email, "code": newest_code(&db, &owner.email).await});
    let (status, answer) = from(&app, &home, VERIFY, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}

/// The limits per sender hold without Redis, over all servers, and for a whole
/// IPv6 network.
#[tokio::test]
async fn one_network_asks_for_a_limited_number_of_codes() {
    let db = TestDatabase::new().await;
    let servers = [server(&db), server(&db)];
    let prefix = network().trim_end_matches("::1").to_string();
    let ask = |i: usize| json!({"email": format!("in-{i}-{}@example.com", uuid::Uuid::new_v4())});
    for i in 0..3 {
        let client = format!("{prefix}::{i}");
        let (status, body) = from(&servers[i % 2], &client, START, ask(i)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let client = format!("{prefix}:1:2:3:4");
    let headers = [("CF-Connecting-IP", client.as_str())];
    let (status, headers, body) =
        send(&servers[1], "POST", START, &headers, None, Some(ask(3))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "RATE_LIMIT_EXCEEDED", "{body}");
    assert!((1..=60).contains(&retry_after(&headers)), "{headers:?}");
    let (status, body) = from(&servers[1], &network(), START, ask(4)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Confirming a billing address has a limit of its own per organization, for
/// whatever addresses it enters, and takes nothing from anybody's sign-in.
#[tokio::test]
async fn confirming_a_billing_address_has_its_own_limit() {
    let db = TestDatabase::new().await;
    let servers = [server(&db), server(&db)];
    let (asking, other) = (tenant(&db).await, tenant(&db).await);

    let mut statuses = Vec::new();
    for i in 0..6 {
        let app = &servers[i % 2];
        let address = format!("in-{}@example.com", uuid::Uuid::new_v4());
        let uri = format!("/api/v1/organizations/{}", asking.org_id);
        let body = json!({"billing_email": address});
        with_key(app, &asking.key, "PUT", &uri, Some(body)).await;
        let auth = format!("Bearer {}", asking.key);
        let client = network();
        let headers = [
            ("Authorization", auth.as_str()),
            ("CF-Connecting-IP", client.as_str()),
        ];
        let (status, headers, body) = send(app, "POST", CONFIRM, &headers, None, None).await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert!(retry_after(&headers) > 60, "{body}");
        }
        statuses.push(status);
    }
    let mut expected = vec![StatusCode::OK; 5];
    expected.push(StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(statuses, expected);

    let uri = format!("/api/v1/organizations/{}", other.org_id);
    let body = json!({"billing_email": format!("new-{}", other.email)});
    with_key(&servers[0], &other.key, "PUT", &uri, Some(body)).await;
    let (status, body) = with_key(&servers[0], &other.key, "POST", CONFIRM, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A confirmation code has five tries, and the next one starts afresh.
#[tokio::test]
async fn a_billing_address_is_confirmed_with_the_newest_code() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let address = format!("new-{}", owner.email);
    let uri = format!("/api/v1/organizations/{}", owner.org_id);
    let body = json!({"billing_email": address});
    with_key(&app, &owner.key, "PUT", &uri, Some(body)).await;

    with_key(&app, &owner.key, "POST", CONFIRM, None).await;
    let first = newest_code(&db, &address).await;
    let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(newest_code(&db, &address).await, first, "the same code");
    assert_eq!(live_codes(&db, &address).await, 1, "valid codes");

    for _ in 0..5 {
        let body = json!({"code": wrong(&first)});
        let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM_CODE, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let body = json!({"code": first});
    let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM_CODE, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body = json!({"code": newest_code(&db, &address).await});
    let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM_CODE, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "verified", "{body}");
}

// ---------------------------------------------------------------------------
// Checking keys while keys are made
// ---------------------------------------------------------------------------

/// Many organizations created at once: (created, refused as busy) so far.
struct Flood {
    created: Arc<AtomicUsize>,
    busy: Arc<AtomicUsize>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

async fn flood(app: &Router, size: usize) -> Flood {
    let flood = Flood {
        created: Arc::default(),
        busy: Arc::default(),
        tasks: Vec::new(),
    };
    let mut flood = flood;
    for _ in 0..size {
        let (app, created, busy) = (app.clone(), flood.created.clone(), flood.busy.clone());
        flood.tasks.push(tokio::spawn(async move {
            let slug = format!("fl-{}", uuid::Uuid::new_v4().simple());
            let body = json!({"name": "Flood", "slug": slug});
            let uri = "/api/v1/organizations";
            let client = network();
            let headers = [("CF-Connecting-IP", client.as_str())];
            let (status, headers, body) = send(&app, "POST", uri, &headers, None, Some(body)).await;
            match status {
                StatusCode::CREATED => created.fetch_add(1, Ordering::SeqCst),
                StatusCode::SERVICE_UNAVAILABLE => {
                    assert!((1..=30).contains(&retry_after(&headers)), "{headers:?}");
                    assert_eq!(body["code"], "SERVICE_UNAVAILABLE", "{body}");
                    busy.fetch_add(1, Ordering::SeqCst)
                }
                other => panic!("{other}: {body}"),
            };
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    flood
}

fn open_registration() -> Settings {
    let mut settings = settings();
    settings.registration.mode = spooled_backend::config::RegistrationMode::Open;
    settings
}

/// A key of the strength every new key has.
async fn make_slow_to_check(db: &TestDatabase, tenant: &Tenant) {
    sqlx::query("UPDATE api_keys SET key_hash = $2 WHERE id = $1")
        .bind(&tenant.key_id)
        .bind(bcrypt::hash(&tenant.key, bcrypt::DEFAULT_COST).unwrap())
        .execute(db.pool())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn making_keys_does_not_hold_up_checking_them() {
    let db = TestDatabase::new().await;
    let app = server_with(&db, None, open_registration());
    let customer = tenant(&db).await;
    make_slow_to_check(&db, &customer).await;

    let flood = flood(&app, 100).await;
    for _ in 0..3 {
        let (status, body) = with_key(&app, &customer.key, "GET", "/api/v1/api-keys", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let created = flood.created.load(Ordering::SeqCst);
    assert!(created < 25, "{created} organizations were created first");

    for task in flood.tasks {
        task.await.expect("an answer");
    }
    let (created, busy) = (
        flood.created.load(Ordering::SeqCst),
        flood.busy.load(Ordering::SeqCst),
    );
    assert!(created > 0 && busy > 0, "{created} created, {busy} busy");
}

/// What can be refused without hashing is refused without waiting for it, and
/// signing in by email never waits for the keys of others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limits_and_sign_in_do_not_wait_for_new_keys() {
    let db = TestDatabase::new().await;
    let app = server_with(&db, None, open_registration());
    let customer = tenant(&db).await;
    // The free plan's keys are used up.
    loop {
        let body = json!({"name": "one more", "queues": ["*"]});
        let uri = "/api/v1/api-keys";
        let (status, _) = with_key(&app, &customer.key, "POST", uri, Some(body)).await;
        if status != StatusCode::CREATED {
            break;
        }
    }
    let home = network();
    let body = json!({"email": customer.email});
    from(&app, &home, START, body).await;
    let code = newest_code(&db, &customer.email).await;
    let slug: String = sqlx::query_scalar("SELECT slug FROM organizations WHERE id = $1")
        .bind(&customer.org_id)
        .fetch_one(db.pool())
        .await
        .unwrap();

    let flood = flood(&app, 100).await;
    let body = json!({"name": "one more", "queues": ["*"]});
    let uri = "/api/v1/api-keys";
    let (status, body) = with_key(&app, &customer.key, "POST", uri, Some(body)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body["code"], "QUOTA_EXCEEDED", "{body}");
    let body = json!({"name": "Taken", "slug": slug});
    let (status, body) = from(&app, &network(), "/api/v1/organizations", body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let body = json!({"email": customer.email, "code": code});
    let (status, body) = from(&app, &home, VERIFY, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let created = flood.created.load(Ordering::SeqCst);
    assert!(created < 25, "{created} organizations were created first");
    for task in flood.tasks {
        task.await.expect("an answer");
    }
}

// ---------------------------------------------------------------------------
// The address of a client
// ---------------------------------------------------------------------------

/// How many of six check-email calls (limit: 10 a minute per client) pass once
/// the first caller has made ten.
async fn eleventh_call(
    db: &TestDatabase,
    settings: Settings,
    first: (&str, Vec<(&'static str, String)>),
    then: (&str, Vec<(&'static str, String)>),
) -> StatusCode {
    let (cache, _redis) = redis().await;
    let app = server_with(db, Some(cache), settings);
    let uri = "/api/v1/auth/check-email?email=nobody@example.com";
    for _ in 0..10 {
        let headers: Vec<_> = first.1.iter().map(|(n, v)| (*n, v.as_str())).collect();
        let (status, _, body) = send(&app, "GET", uri, &headers, Some(first.0), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let headers: Vec<_> = then.1.iter().map(|(n, v)| (*n, v.as_str())).collect();
    send(&app, "GET", uri, &headers, Some(then.0), None).await.0
}

/// Without a setting nobody chooses the address they are counted under, also not
/// behind a proxy in a private network that passes on what the client sent.
#[tokio::test]
async fn an_address_in_a_header_counts_only_when_the_header_is_named() {
    const REFUSED: StatusCode = StatusCode::TOO_MANY_REQUESTS;
    let db = TestDatabase::new().await;
    let unique = || {
        let id = uuid::Uuid::new_v4().as_u128();
        format!("10.{}.{}.{}", id as u8, (id >> 8) as u8, (id >> 16) as u8)
    };
    let named = |header: &str, hops: usize| {
        let mut settings = Settings::load_for_testing();
        settings.trusted_proxy.client_ip_header = Some(header.to_string());
        settings.trusted_proxy.forwarded_hops = hops;
        settings
    };

    for header in ["CF-Connecting-IP", "X-Real-IP", "X-Forwarded-For"] {
        let peer = unique();
        let headers = || vec![(header, network())];
        let settings = Settings::load_for_testing();
        let status = eleventh_call(&db, settings, (&peer, headers()), (&peer, headers())).await;
        assert_eq!(status, REFUSED, "{header} is not named");
    }

    // The named header counts, another one does not.
    let (peer, client) = (unique(), network());
    let both = |real: &str| {
        vec![
            ("CF-Connecting-IP", network()),
            ("X-Real-IP", real.to_string()),
        ]
    };
    let first = (peer.as_str(), both(&client));
    let status = eleventh_call(
        &db,
        named("X-Real-IP", 0),
        first.clone(),
        (&peer, both(&client)),
    )
    .await;
    assert_eq!(status, REFUSED, "the same client");
    let (peer, client) = (unique(), network());
    let status = eleventh_call(
        &db,
        named("X-Real-IP", 0),
        (&peer, both(&client)),
        (&peer, both(&network())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "another client");

    // What is no address does not make a client of its own.
    let peer = unique();
    let junk = || vec![("X-Real-IP", format!("x{}", uuid::Uuid::new_v4()))];
    let status = eleventh_call(&db, named("X-Real-IP", 0), (&peer, junk()), (&peer, junk())).await;
    assert_eq!(status, REFUSED, "no address");
}

// ---------------------------------------------------------------------------
// Keys, sessions and the webhook token
// ---------------------------------------------------------------------------

/// A key is renamed while it is being revoked: it stays revoked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renaming_a_key_does_not_undo_what_happens_to_it_meanwhile() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let (_, worker_id) = api_key(&db, &owner.org_id, &["a", "b"], false).await;

    let mut revoke = db.pool().begin().await.unwrap();
    sqlx::query("UPDATE api_keys SET is_active = FALSE, queues = '{a}' WHERE id = $1")
        .bind(&worker_id)
        .execute(&mut *revoke)
        .await
        .unwrap();
    let rename = {
        let (app, key, uri) = (
            app.clone(),
            owner.key.clone(),
            format!("/api/v1/api-keys/{worker_id}"),
        );
        let body = json!({"name": "new name"});
        tokio::spawn(async move { with_key(&app, &key, "PUT", &uri, Some(body)).await })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!rename.is_finished(), "the rename waits for the revoke");
    revoke.commit().await.unwrap();

    let (status, body) = rename.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "new name", "{body}");
    assert_eq!(body["is_active"], false, "{body}");
    assert_eq!(body["queues"], json!(["a"]), "{body}");
}

async fn sign_in(db: &TestDatabase, app: &Router, email: &str) -> Value {
    let home = network();
    let (status, body) = from(app, &home, START, json!({"email": email})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let code = newest_code(db, email).await;
    let body = json!({"email": email, "code": code});
    let (status, body) = from(app, &home, VERIFY, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The key behind email sessions can be renamed and switched off, and nothing
/// else. One that was changed before is replaced at the next sign-in.
#[tokio::test]
async fn the_key_of_email_sessions_keeps_its_rights() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let session = sign_in(&db, &app, &owner.email).await;
    let system_key = || async {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM api_keys WHERE organization_id = $1 AND is_system \
             ORDER BY created_at DESC",
        )
        .bind(&owner.org_id)
        .fetch_all(db.pool())
        .await
        .unwrap();
        ids[0].clone()
    };
    let uri = format!("/api/v1/api-keys/{}", system_key().await);

    for change in [
        json!({"queues": ["emails"]}),
        json!({"rate_limit": 1}),
        json!({"expires_at": chrono::Utc::now() + chrono::Duration::hours(1)}),
    ] {
        let (status, body) = with_key(&app, &owner.key, "PUT", &uri, Some(change.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{change}: {body}");
    }
    let change = json!({"name": "Dashboard", "queues": ["*"], "is_active": true});
    let (status, body) = with_key(&app, &owner.key, "PUT", &uri, Some(change)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "nothing but the name changes: {body}"
    );
    assert_eq!(body["name"], "Dashboard");
    let access = session["access_token"].as_str().unwrap();
    let (status, body) = with_key(&app, access, "GET", "/api/v1/api-keys", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Switched off it stays off: a session of a former address would come back.
    let off = json!({"is_active": false});
    let (status, body) = with_key(&app, &owner.key, "PUT", &uri, Some(off)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let on = json!({"is_active": true});
    let (status, body) = with_key(&app, &owner.key, "PUT", &uri, Some(on)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = with_key(&app, access, "GET", "/api/v1/api-keys", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // Rows as earlier versions allowed them.
    for damage in [
        "UPDATE api_keys SET queues = '{emails}' WHERE id = $1",
        "UPDATE api_keys SET expires_at = NOW() - INTERVAL '1 day' WHERE id = $1",
    ] {
        sign_in(&db, &app, &owner.email).await;
        sqlx::query(damage)
            .bind(system_key().await)
            .execute(db.pool())
            .await
            .unwrap();
        let session = sign_in(&db, &app, &owner.email).await;
        let access = session["access_token"].as_str().unwrap();
        let (status, body) = with_key(&app, access, "GET", "/api/v1/api-keys", None).await;
        assert_eq!(status, StatusCode::OK, "after {damage}: {body}");
    }
}

/// Every token names an organization and a key; they have to belong together.
#[tokio::test]
async fn a_token_counts_for_the_organization_of_its_key() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let (one, two) = (tenant(&db).await, tenant(&db).await);
    let token = |org: &str, kind: &str| {
        let now = chrono::Utc::now().timestamp();
        let claims = json!({
            "sub": org, "org_id": org, "api_key_id": one.key_id, "queues": ["*"],
            "iat": now, "nbf": now, "exp": now + 3600, "token_type": kind,
            "jti": uuid::Uuid::new_v4().to_string(), "sid": uuid::Uuid::new_v4().to_string(),
        });
        let secret = settings().jwt.secret;
        let key = jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()).unwrap();
        jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key).unwrap()
    };
    for (org, expected) in [
        (&one.org_id, StatusCode::OK),
        (&two.org_id, StatusCode::UNAUTHORIZED),
    ] {
        let access = token(org, "access");
        for uri in ["/api/v1/auth/me", "/api/v1/api-keys"] {
            let (status, body) = with_key(&app, &access, "GET", uri, None).await;
            assert_eq!(status, expected, "{uri}: {body}");
        }
        let body = json!({"refresh_token": token(org, "refresh")});
        let (status, body) = from(&app, &network(), "/api/v1/auth/refresh", body).await;
        assert_eq!(status, expected, "refresh: {body}");
    }
}

/// A renewed session says what its key may do now, and ends with the
/// organization.
#[tokio::test]
async fn a_renewed_session_follows_its_key() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let (key, id) = api_key(&db, &owner.org_id, &["*"], false).await;
    let login = json!({"api_key": key});
    let (status, tokens) = from(&app, &network(), "/api/v1/auth/login", login).await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    sqlx::query("UPDATE api_keys SET queues = '{emails}' WHERE id = $1")
        .bind(&id)
        .execute(db.pool())
        .await
        .unwrap();

    let check = json!({"token": tokens["access_token"]});
    let (_, body) = from(&app, &network(), "/api/v1/auth/validate", check).await;
    assert_eq!(body["claims"]["queues"], json!(["emails"]), "{body}");
    let renew = json!({"refresh_token": tokens["refresh_token"]});
    let uri = "/api/v1/auth/refresh";
    let (status, body) = from(&app, &network(), uri, renew.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let payload = body["access_token"].as_str().unwrap().split('.').nth(1);
    let payload = base64::Engine::decode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        payload.unwrap(),
    )
    .unwrap();
    let claims: Value = serde_json::from_slice(&payload).unwrap();
    assert_eq!(claims["queues"], json!(["emails"]), "{claims}");
    // Signed in stays signed in: the same refresh token goes on working.
    let (status, body) = from(&app, &network(), uri, renew.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    sqlx::query("UPDATE organizations SET plan_tier = 'deleted' WHERE id = $1")
        .bind(&owner.org_id)
        .execute(db.pool())
        .await
        .unwrap();
    let (status, body) = from(&app, &network(), uri, renew).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}

/// The inbound webhook token is made by the server. Settings that carry one, an
/// empty one or an old one, are stored without it.
#[tokio::test]
async fn the_webhook_token_is_made_by_the_server() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let uri = format!("/api/v1/organizations/{}", owner.org_id);
    let token = || async {
        let uri = "/api/v1/organizations/webhook-token";
        let (_, body) = with_key(&app, &owner.key, "GET", uri, None).await;
        body["webhook_token"].as_str().map(str::to_string)
    };

    for sent in [json!(""), json!(null), json!(1), json!("mine")] {
        let settings = json!({"webhook_token": sent, "theme": "dark"});
        let body = json!({"settings": settings});
        let (status, body) = with_key(&app, &owner.key, "PUT", &uri, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["settings"]["theme"], "dark", "{body}");
        assert_eq!(token().await.as_deref(), Some("whk_seeded"), "sent {sent}");
    }

    // Read, rotate, write back what was read.
    let (_, read) = with_key(&app, &owner.key, "GET", &uri, None).await;
    let rotate = "/api/v1/organizations/webhook-token/regenerate";
    let (_, rotated) = with_key(&app, &owner.key, "POST", rotate, Some(json!({}))).await;
    let body = json!({"settings": read["settings"]});
    with_key(&app, &owner.key, "PUT", &uri, Some(body)).await;
    assert_eq!(token().await.as_deref(), rotated["webhook_token"].as_str());

    // An empty one from before lets nobody in, and the next change repairs it.
    sqlx::query("UPDATE organizations SET settings = '{\"webhook_token\": \"\"}' WHERE id = $1")
        .bind(&owner.org_id)
        .execute(db.pool())
        .await
        .unwrap();
    let ingest = format!("/api/v1/webhooks/{}/custom", owner.org_id);
    let job = json!({"queue_name": "in", "payload": {"a": 1}});
    let headers = [("X-Webhook-Token", "")];
    let (status, _, body) = send(&app, "POST", &ingest, &headers, None, Some(job)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    let body = json!({"settings": {"theme": "dark"}});
    with_key(&app, &owner.key, "PUT", &uri, Some(body)).await;
    let repaired = token().await.expect("a token");
    assert!(repaired.starts_with("whk_") && repaired.len() > 20);
}

// ---------------------------------------------------------------------------
// Signing in with a key
// ---------------------------------------------------------------------------

/// Many processes with one key sign in at the same time; only failures count.
#[tokio::test]
async fn only_failed_sign_ins_are_counted() {
    let db = TestDatabase::new().await;
    let (cache, _redis) = redis().await;
    let app = server_with(&db, Some(cache), settings());
    let owner = tenant(&db).await;
    let uri = "/api/v1/auth/login";
    for i in 0..12 {
        let body = json!({"api_key": owner.key});
        let (status, body) = from(&app, &network(), uri, body).await;
        assert_eq!(status, StatusCode::OK, "sign-in {i}: {body}");
    }

    let unknown = format!("sp_test_{}", uuid::Uuid::new_v4().simple());
    let mut last = None;
    for i in 0..6 {
        let client = network();
        let headers = [("CF-Connecting-IP", client.as_str())];
        let body = Some(json!({"api_key": unknown}));
        let (status, headers, body) = send(&app, "POST", uri, &headers, None, body).await;
        if i < 5 {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        }
        last = Some((status, headers, body));
    }
    let (status, headers, body) = last.unwrap();
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!((1..=60).contains(&retry_after(&headers)), "{headers:?}");
}

/// Redis remembers a refused key for a minute. Switched on again, the key works at once.
#[tokio::test]
async fn a_key_switched_on_again_works_at_once() {
    let db = TestDatabase::new().await;
    let (cache, _redis) = redis().await;
    let app = server_with(&db, Some(cache), settings());
    let t = tenant(&db).await;
    let (key, id) = api_key(&db, &t.org_id, &["*"], false).await;
    let uri = format!("/api/v1/api-keys/{id}");
    let list = "/api/v1/organizations";

    for on in [false, true] {
        let body = Some(json!({"is_active": on}));
        let (status, body) = with_key(&app, &t.key, "PUT", &uri, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = with_key(&app, &key, "GET", list, None).await;
        let expected = if on {
            StatusCode::OK
        } else {
            StatusCode::UNAUTHORIZED
        };
        assert_eq!(status, expected, "{body}");
    }
}

/// Others may have used up the tries of an address. The code of the one who is
/// refused then was not looked at, so it still works after the wait.
#[tokio::test]
async fn a_refused_try_does_not_spend_the_billing_code() {
    let db = TestDatabase::new().await;
    let app = server(&db);
    let owner = tenant(&db).await;
    let target = format!("new-{}", owner.email);
    let set = |t: &Tenant| format!("/api/v1/organizations/{}", t.org_id);
    let address = Some(json!({ "billing_email": target }));

    for _ in 0..2 {
        let stranger = tenant(&db).await;
        with_key(&app, &stranger.key, "PUT", &set(&stranger), address.clone()).await;
        for _ in 0..5 {
            let (status, body) = with_key(&app, &stranger.key, "POST", CONFIRM, None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            for _ in 0..5 {
                let wrong = Some(json!({"code": "abcdef"}));
                with_key(&app, &stranger.key, "POST", CONFIRM_CODE, wrong).await;
            }
        }
    }

    with_key(&app, &owner.key, "PUT", &set(&owner), address).await;
    sqlx::query("DELETE FROM sign_in_counts WHERE resets_at > NOW() AND count = 10")
        .execute(db.pool())
        .await
        .unwrap();
    let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let code: String = sqlx::query_scalar(
        "SELECT substr(code, 8) FROM email_login_codes \
         WHERE organization_id = $1 AND code LIKE 'verify:%'",
    )
    .bind(&owner.org_id)
    .fetch_one(db.pool())
    .await
    .unwrap();
    let right = Some(json!({ "code": code }));
    for _ in 0..6 {
        let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM_CODE, right.clone()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    }

    // The hour is over.
    sqlx::query("DELETE FROM sign_in_counts")
        .execute(db.pool())
        .await
        .unwrap();
    let (status, body) = with_key(&app, &owner.key, "POST", CONFIRM_CODE, right).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
