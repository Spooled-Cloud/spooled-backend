//! Email login handlers for passwordless authentication
//!
//! This module provides endpoints for:
//! - Starting email login flow (sends 6-digit code)
//! - Verifying email login code (returns JWT tokens)

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, Utc};
use jsonwebtoken::{encode, EncodingKey, Header};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};
use uuid::Uuid;
use validator::Validate;

use super::sign_in_counts::{Bucket, SignInCounts, Spend};
use crate::api::middleware::client_ip::{resolve_client_addr, PeerAddr};
use crate::api::middleware::validation::ValidatedJson;
use crate::api::AppState;
use crate::config::{EmailProvider, RegistrationMode};
use crate::error::{AppError, AppResult, ErrorResponse};

/// How long a code is valid after it was mailed, in minutes. Asking again mails
/// the same code and starts this time afresh.
const CODE_VALIDITY_MINUTES: i32 = 10;
/// A code is mailed again until this many minutes after it was made; then a new
/// one takes its place.
const CODE_REUSE_MINUTES: i32 = 50;

// Limits on signing in by email. Anybody can ask for a code and type one, for any
// address, so what strangers do must not keep the owner out:
//
// - Limits that refuse are counted per client network, or per address and client
//   network. There is one valid code per address, and nobody but its user ends it.
// - Limits per address over all networks are there against floods of mail and
//   against guessing from many networks. The first only leaves out mails that
//   would repeat a code. The second is the one that can refuse the owner, so a
//   network that has signed in with the address before is outside of it, and a new
//   one gets its first tries up to a higher limit.

/// Codes one client network may ask for per minute, for any address.
const MAX_STARTS_PER_CLIENT_PER_MINUTE: i32 = 3;
/// Codes one client network may ask for per hour, for any address.
const MAX_STARTS_PER_CLIENT_PER_HOUR: i32 = 10;
/// Codes one client network may ask for per hour, for the same address.
const MAX_STARTS_PER_ADDRESS_AND_CLIENT: i32 = 5;
/// Mails to one address per hour. Beyond them, asking keeps the code valid that
/// is in the mailbox and sends nothing.
const MAX_CODE_MAILS_PER_ADDRESS: i32 = 20;

/// Wrong codes one client network may type for an address. Asking for a code gives
/// new tries.
const MAX_TRIES_PER_CLIENT: i32 = 5;
/// The same per hour, however often a code is asked for.
const MAX_TRIES_PER_CLIENT_PER_HOUR: i32 = 10;
/// Wrong codes per address and hour from all networks that never signed in with it.
const MAX_TRIES_PER_ADDRESS: i32 = 40;
/// The same limit for the first [`FIRST_TRIES`] of a network in an hour. Together
/// they bound guessing: 120 tries an hour at one code out of 10^6.
const MAX_FIRST_TRIES_PER_ADDRESS: i32 = 120;
const FIRST_TRIES: i32 = 2;
/// Wrong tries of one login code. It ends then for networks that never signed in
/// with the address, and whoever asks next gets a new one. Reached only together
/// with the limit above, or by a code that is used across two of its hours.
const MAX_TRIES_PER_CODE: i32 = MAX_FIRST_TRIES_PER_ADDRESS;

/// Wrong tries of one billing-email code. Only keys of the organization that asked
/// for it can type it, so the code itself ends.
const MAX_CODE_ATTEMPTS: i32 = 5;
/// Billing-email codes per organization and hour, for whatever addresses.
const MAX_CONFIRMATIONS_PER_ORG: i32 = 5;
/// Billing-email codes per client network and hour, for whatever organizations.
const MAX_CONFIRMATIONS_PER_CLIENT: i32 = 10;
/// Wrong billing-email codes per address and hour from all organizations.
const MAX_CONFIRMATION_TRIES_PER_ADDRESS: i32 = 50;

const MINUTE: i64 = 60;
const HOUR: i64 = 3600;

/// Rate limit: max email checks per IP per minute
const MAX_EMAIL_CHECKS_PER_MINUTE: i64 = 10;
/// Rate limit: max email checks per IP per hour
const MAX_EMAIL_CHECKS_PER_HOUR: i64 = 60;
/// Upper bound for one Turnstile siteverify call.
const TURNSTILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Error of the public email-code routes: an [`AppError`], or a finished
/// response for the answers `AppError` has no shape for — a 429 that names
/// the wait (with `Retry-After`) and a 400 `CAPTCHA_FAILED`.
pub enum EmailCodeError {
    App(AppError),
    Response(Box<Response>),
}

impl From<AppError> for EmailCodeError {
    fn from(err: AppError) -> Self {
        Self::App(err)
    }
}

impl From<sqlx::Error> for EmailCodeError {
    fn from(err: sqlx::Error) -> Self {
        Self::App(AppError::Database(err))
    }
}

impl IntoResponse for EmailCodeError {
    fn into_response(self) -> Response {
        match self {
            Self::App(err) => err.into_response(),
            Self::Response(res) => *res,
        }
    }
}

/// 429 `RATE_LIMIT_EXCEEDED` with `Retry-After` and a message naming the wait.
fn too_many_requests(message: String, retry_after_secs: u64) -> EmailCodeError {
    let body = ErrorResponse {
        code: "RATE_LIMIT_EXCEEDED".to_string(),
        message,
        details: Some(serde_json::json!({ "retry_after_seconds": retry_after_secs })),
    };
    let mut res = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
    res.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from(retry_after_secs),
    );
    EmailCodeError::Response(Box::new(res))
}

/// 400 `CAPTCHA_FAILED` (contract C2).
fn captcha_failed(message: &str) -> EmailCodeError {
    let body = ErrorResponse {
        code: "CAPTCHA_FAILED".to_string(),
        message: message.to_string(),
        details: None,
    };
    EmailCodeError::Response(Box::new(
        (StatusCode::BAD_REQUEST, Json(body)).into_response(),
    ))
}

/// "45 seconds", "1 minute", "7 minutes" — a wait as a person reads it.
fn wait_text(secs: u64) -> String {
    let secs = secs.max(1);
    if secs < 60 {
        format!("{secs} second{}", if secs == 1 { "" } else { "s" })
    } else {
        let minutes = secs.div_ceil(60);
        format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" })
    }
}

/// Spend one unit of a limit, or refuse with `reason` and the wait.
async fn spend_or_refuse(
    counts: &SignInCounts<'_>,
    bucket: &Bucket,
    limit: i32,
    window_secs: i64,
    reason: &str,
) -> Result<i32, EmailCodeError> {
    match counts.spend(bucket, limit, window_secs).await? {
        Spend::Counted(count) => Ok(count),
        Spend::Refused(wait) => Err(too_many_requests(
            format!("{reason} try again in {}.", wait_text(wait)),
            wait,
        )),
    }
}

/// Resolve the live organization whose VERIFIED billing email is `$1`
/// (already lower-cased). An unverified address never resolves a login: anyone
/// with an API key can type any address into their org settings.
const VERIFIED_ORG_BY_EMAIL: &str = "SELECT id FROM organizations \
     WHERE lower(billing_email) = $1 \
       AND billing_email_verified_at IS NOT NULL \
       AND plan_tier <> 'deleted' \
     ORDER BY billing_email_verified_at ASC, id ASC \
     LIMIT 1";

/// Prefix for billing-email verification codes stored in `email_login_codes`.
/// They must never be accepted by the login flow: the code proves the address,
/// it does not authorize a login into the organization that requested it.
const VERIFY_CODE_PREFIX: &str = "verify:";

/// Check email availability request
#[derive(Debug, Deserialize, Validate)]
pub struct CheckEmailRequest {
    #[validate(email(message = "Invalid email format"))]
    pub email: String,
}

/// Check email availability response
///
/// `available` and `exists` describe the address only for a caller that sends
/// the admin key. Everyone else gets `available: true, exists: false` for every
/// address, so the route cannot be used to find out who has an account (email
/// enumeration). The fields stay so existing SDK clients keep parsing it.
#[derive(Debug, Serialize)]
pub struct CheckEmailResponse {
    /// Whether the email is available (no account exists). Always `true`
    /// without the admin key.
    pub available: bool,
    /// Whether an account exists with this email. Always `false` without the
    /// admin key.
    pub exists: bool,
    /// Whether the email signup flow is accepting new accounts.
    ///
    /// The marketing signup page already gates on this field. Without it the
    /// form sent a verification code and then failed at `signup/complete` when
    /// `EMAIL_SIGNUP_ENABLED=false`.
    pub signup_enabled: bool,
}

/// Report whether email signup is open (and, to the operator, whether an
/// address is registered)
///
/// GET /api/v1/auth/check-email?email=...
///
/// Only a request with a valid `X-Admin-Key` learns whether the address has an
/// account. Anyone else gets the same answer for every well-formed address and
/// learns it only from `/auth/email/verify`, after the emailed code proves they
/// read that mailbox. Rate limited per client either way.
pub async fn check_email(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    PeerAddr(peer): PeerAddr,
    axum::extract::Query(query): axum::extract::Query<CheckEmailRequest>,
) -> AppResult<Json<CheckEmailResponse>> {
    // The derive was present but `.validate()` was never called, so arbitrary
    // strings reached the query (and, before this rewrite, the database).
    query
        .validate()
        .map_err(|e| AppError::Validation(e.to_string()))?;

    let email = query.email.trim().to_lowercase();

    // Extract IP for rate limiting
    let client_ip = extract_client_ip(&state, &headers, peer);

    // Rate limiting lives in Redis, like every other limiter in this codebase.
    //
    // It used to be implemented by INSERTing a marker row into
    // `email_login_codes` per request (with `code` holding the IP and `email`
    // holding "check:<address>") and then COUNTing those rows twice per request.
    // That made an unauthenticated endpoint write a permanent row per call, into
    // a table it also scanned — so it got slower the more it was abused, and it
    // slowed the login path with it. `verify()` even carries a defensive
    // `code NOT LIKE 'signup:%'` filter because this column overloading has
    // already broken login once.
    check_email_rate_limit(
        &state,
        &client_ip,
        "minute",
        MAX_EMAIL_CHECKS_PER_MINUTE,
        60,
        "Too many requests. Please try again in a minute.",
    )
    .await?;
    check_email_rate_limit(
        &state,
        &client_ip,
        "hour",
        MAX_EMAIL_CHECKS_PER_HOUR,
        3600,
        "Too many requests. Please try again later.",
    )
    .await?;

    // Without the admin key the database is not read at all, so neither the
    // body nor the response time depends on whether the address is registered.
    let exists = if crate::api::middleware::admin_auth::request_has_admin_key(&state, &headers) {
        let org: Option<(String,)> = sqlx::query_as(VERIFIED_ORG_BY_EMAIL)
            .bind(&email)
            .fetch_optional(state.db.pool())
            .await?;
        org.is_some()
    } else {
        false
    };

    Ok(Json(CheckEmailResponse {
        available: !exists,
        exists,
        signup_enabled: state.settings.registration.email_signup_enabled,
    }))
}

/// One window of the `check-email` per-IP throttle.
///
/// Fails OPEN when Redis is unavailable, matching the self-host default in
/// `plan_rate_limit` — this endpoint gates signup UX, and breaking signup for
/// every self-hosted deployment without Redis would be worse than the
/// enumeration risk it mitigates. When `RATE_LIMIT_FAIL_CLOSED` is set (hosted
/// SaaS), it denies instead.
async fn check_email_rate_limit(
    state: &AppState,
    client_ip: &str,
    window_label: &str,
    max_requests: i64,
    window_secs: u64,
    message: &str,
) -> AppResult<()> {
    let Some(ref cache) = state.cache else {
        if state.settings.rate_limit.fail_closed_on_redis_error {
            warn!("Redis not configured; denying check-email (RATE_LIMIT_FAIL_CLOSED)");
            return Err(AppError::RateLimit(message.to_string()));
        }
        return Ok(());
    };

    let key = format!("check_email:{}:{}", window_label, client_ip);
    match cache
        .check_rate_limit(&key, max_requests.max(1) as u32, window_secs)
        .await
    {
        Ok(result) if !result.allowed => {
            warn!(ip = %client_ip, window = %window_label, "Email check rate limit exceeded");
            Err(AppError::RateLimit(message.to_string()))
        }
        Ok(_) => Ok(()),
        Err(e) => {
            if state.settings.rate_limit.fail_closed_on_redis_error {
                warn!(error = %e, "Redis error during check-email rate limit; denying (fail-closed)");
                return Err(AppError::RateLimit(message.to_string()));
            }
            warn!(error = %e, "Redis error during check-email rate limit; allowing");
            Ok(())
        }
    }
}

/// Client IP for abuse controls.
///
/// Delegates to the shared, trusted-proxy-aware extractor so this endpoint and
/// the rate-limit middleware agree on who the caller is. This module previously
/// had its own extractor that (correctly) preferred `CF-Connecting-IP` while the
/// middleware's (incorrectly) took the client-supplied leftmost
/// `X-Forwarded-For` — two implementations, and the security-critical one was
/// the weaker. The TCP peer decides whether edge headers are believed at all.
fn extract_client_ip(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    peer: Option<std::net::IpAddr>,
) -> String {
    crate::api::middleware::client_ip::client_ip_from_peer(
        headers,
        peer,
        &state.settings.trusted_proxy,
    )
}

/// Cloudflare Turnstile siteverify answer.
#[derive(Debug, Deserialize)]
struct TurnstileVerdict {
    success: bool,
    #[serde(default, rename = "error-codes")]
    error_codes: Vec<String>,
}

/// Check a Turnstile token with Cloudflare (only called when
/// `TURNSTILE_SECRET_KEY` is set).
///
/// Fails closed: a token that could not be verified is not a verified token.
/// The widget hands out a fresh token on retry, so a passing siteverify hiccup
/// costs the user one more click.
async fn verify_turnstile(
    verify_url: &str,
    secret: &str,
    token: Option<&str>,
    remote_ip: Option<&str>,
) -> Result<(), EmailCodeError> {
    let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) else {
        return Err(captcha_failed(
            "Complete the verification challenge and try again.",
        ));
    };
    let mut form = vec![("secret", secret), ("response", token)];
    if let Some(ip) = remote_ip {
        form.push(("remoteip", ip));
    }

    let verdict = match reqwest::Client::builder()
        .timeout(TURNSTILE_TIMEOUT)
        .build()
    {
        Ok(client) => match client.post(verify_url).form(&form).send().await {
            Ok(res) if res.status().is_success() => match res.json::<TurnstileVerdict>().await {
                Ok(verdict) => Some(verdict),
                Err(e) => {
                    error!(error = %e, "Turnstile siteverify returned an unreadable answer");
                    None
                }
            },
            Ok(res) => {
                error!(status = %res.status(), "Turnstile siteverify failed");
                None
            }
            Err(e) => {
                error!(error = %e, "Turnstile siteverify unreachable");
                None
            }
        },
        Err(e) => {
            error!(error = %e, "Failed to build the Turnstile client");
            None
        }
    };

    match verdict {
        Some(verdict) if verdict.success => Ok(()),
        Some(verdict) => {
            warn!(errors = ?verdict.error_codes, "Turnstile token rejected");
            Err(captcha_failed(
                "Verification failed. Please complete the challenge again.",
            ))
        }
        None => Err(captcha_failed(
            "Verification could not be completed. Please try again.",
        )),
    }
}

/// Start email login request
#[derive(Debug, Deserialize, Validate)]
pub struct StartEmailLoginRequest {
    #[validate(email(message = "Invalid email format"))]
    pub email: String,
    /// Cloudflare Turnstile token; checked only when `TURNSTILE_SECRET_KEY` is set.
    #[serde(default)]
    #[validate(length(max = 2048, message = "Invalid verification token"))]
    pub turnstile_token: Option<String>,
}

/// Start email login response
#[derive(Debug, Serialize)]
pub struct StartEmailLoginResponse {
    pub message: String,
    /// Email sent to (masked for privacy)
    pub email_sent_to: String,
}

/// Start email login - sends a 6-digit code
///
/// POST /api/v1/auth/email/start
pub async fn start(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    PeerAddr(peer): PeerAddr,
    ValidatedJson(request): ValidatedJson<StartEmailLoginRequest>,
) -> Result<Json<StartEmailLoginResponse>, EmailCodeError> {
    // Per client first: it is cheap, and it also bounds how often one client
    // can make us call Turnstile, or mail many different addresses.
    let client_ip = extract_client_ip(&state, &headers, peer);
    let counts = SignInCounts::new(&state);
    let client_hour = counts.bucket("ask-hour", &[&client_ip]);
    for (bucket, limit, window) in [
        (
            &counts.bucket("ask-minute", &[&client_ip]),
            MAX_STARTS_PER_CLIENT_PER_MINUTE,
            MINUTE,
        ),
        (&client_hour, MAX_STARTS_PER_CLIENT_PER_HOUR, HOUR),
    ] {
        spend_or_refuse(
            &counts,
            bucket,
            limit,
            window,
            "Too many login codes requested from this network. Please",
        )
        .await
        .inspect_err(|_| warn!(ip = %client_ip, "Too many login codes requested"))?;
    }

    if let Some(secret) = state.settings.turnstile.secret_key.as_deref() {
        let remote_ip = resolve_client_addr(&headers, peer, &state.settings.trusted_proxy);
        verify_turnstile(
            &state.settings.turnstile.verify_url,
            secret,
            request.turnstile_token.as_deref(),
            remote_ip.map(|ip| ip.to_string()).as_deref(),
        )
        .await?;
    }

    let email = request.email.to_lowercase().trim().to_string();

    let client_address = counts.bucket("ask-address", &[&email, &client_ip]);
    spend_or_refuse(
        &counts,
        &client_address,
        MAX_STARTS_PER_ADDRESS_AND_CLIENT,
        HOUR,
        "A code was sent to this address several times. Use the one in the newest mail, or",
    )
    .await
    .inspect_err(|_| {
        warn!(ip = %client_ip, email = %mask_email(&email), "Too many login codes requested");
    })?;

    // Check if email is associated with an organization
    let org: Option<(String,)> = sqlx::query_as(VERIFIED_ORG_BY_EMAIL)
        .bind(&email)
        .fetch_optional(state.db.pool())
        .await?;

    let org_id = org.map(|(id,)| id);

    let code = current_code(&state, &email, CodePurpose::Login, org_id.as_deref()).await?;
    counts
        .clear(&[&counts.bucket("try", &[&email, &client_ip])])
        .await?;

    // Beyond the limit a mail is left out only if it would repeat a code that has
    // arrived, and never for a network the owner has signed in from.
    let mails = counts.bucket("mail", &[&email]);
    let mailed = counts.bucket("mailed", &[&code.id.to_string()]);
    let known = counts.bucket("signed-in", &[&email, &client_ip]);
    let within_limit = matches!(
        counts
            .spend(&mails, MAX_CODE_MAILS_PER_ADDRESS, HOUR)
            .await?,
        Spend::Counted(_)
    );
    if within_limit || counts.is_known(&known).await? || !counts.is_known(&mailed).await? {
        if let Err(e) = send_code_email(&state, &email, &code.code, CodePurpose::Login).await {
            // A mail that did not go out uses up nothing for the hour.
            for bucket in [&client_hour, &client_address] {
                counts.give_back(bucket).await?;
            }
            if within_limit {
                counts.give_back(&mails).await?;
            }
            return Err(e.into());
        }
        counts.spend(&mailed, i32::MAX, HOUR).await?;
    }
    counts.prune().await;

    // Mask email for response
    let masked_email = mask_email(&email);

    info!(email = %masked_email, "Login code sent");

    Ok(Json(StartEmailLoginResponse {
        message: "Login code sent to your email".to_string(),
        email_sent_to: masked_email,
    }))
}

/// Verify email login request
#[derive(Debug, Deserialize, Validate)]
pub struct VerifyEmailLoginRequest {
    #[validate(email(message = "Invalid email format"))]
    pub email: String,
    #[validate(length(equal = 6, message = "Code must be 6 digits"))]
    pub code: String,
}

/// Verify email login response (same as API key login)
#[derive(Debug, Serialize)]
pub struct VerifyEmailLoginResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: String,
    pub expires_in: i64,
    pub refresh_expires_in: i64,
}

/// Verify email response for signup flow (no existing account)
#[derive(Debug, Serialize)]
pub struct VerifyEmailSignupResponse {
    /// Signup token to complete registration (short-lived)
    pub signup_token: String,
    /// The verified email
    pub email: String,
    /// Token expiration in seconds
    pub expires_in: i64,
    /// An organization already uses this address as an UNCONFIRMED billing
    /// email. Its owner should sign in with an API key and confirm the address
    /// instead of creating a second organization; anyone else can sign up.
    pub unverified_org_exists: bool,
}

/// Combined response for email verification
#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub enum VerifyEmailResponse {
    /// Existing account - logged in
    #[serde(rename = "login")]
    Login(VerifyEmailLoginResponse),
    /// New email - signup needed
    #[serde(rename = "signup")]
    Signup(VerifyEmailSignupResponse),
}

/// JWT Claims structure (same as auth.rs)
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Claims {
    sub: String,
    api_key_id: String,
    org_id: String,
    iat: i64,
    exp: i64,
    nbf: i64,
    jti: String,
    queues: Vec<String>,
    token_type: String,
    /// Email used for login (for email-based auth)
    email: Option<String>,
    /// Login session id shared by the access/refresh pair (see `auth::Claims::sid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sid: Option<String>,
}

/// Verify email login - validates code and returns JWT or signup token
///
/// POST /api/v1/auth/email/verify
///
/// Returns:
/// - If email has an existing organization: login tokens
/// - If email is new: signup token to complete registration
pub async fn verify(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    PeerAddr(peer): PeerAddr,
    ValidatedJson(request): ValidatedJson<VerifyEmailLoginRequest>,
) -> Result<Json<VerifyEmailResponse>, EmailCodeError> {
    let email = request.email.to_lowercase().trim().to_string();
    let code = request.code.trim().to_string();

    let valid: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
        r#"
        SELECT id, code, organization_id
        FROM email_login_codes
        WHERE email = $1
          AND expires_at > NOW()
          AND used_at IS NULL
          -- Signup tokens ("signup:<token>") live in this same table; excluding them
          -- stops a pending signup row from shadowing the real 6-digit login code.
          AND code NOT LIKE 'signup:%'
          -- Billing-email verification codes prove an address for one org;
          -- accepting them here would log their recipient into that org.
          AND code NOT LIKE 'verify:%'
        ORDER BY created_at DESC, id
        LIMIT 1
        "#,
    )
    .bind(&email)
    .fetch_optional(state.db.pool())
    .await?;

    let Some((code_id, stored_code, org_id)) = valid else {
        warn!(email = %mask_email(&email), "No valid login code found");
        return Err(AppError::Authentication(
            "Invalid or expired code. Please request a new one.".to_string(),
        )
        .into());
    };

    // Counted before the comparison, so that parallel requests cannot share a try.
    let client_ip = extract_client_ip(&state, &headers, peer);
    let tries = LoginTries::spend(&state, &email, &client_ip)
        .await
        .inspect_err(|_| {
            warn!(ip = %client_ip, email = %mask_email(&email), "Too many login codes tried");
        })?;

    let charged = sqlx::query(
        "UPDATE email_login_codes SET attempts = attempts + 1 \
         WHERE id = $1 AND (attempts < $2 OR $3)",
    )
    .bind(code_id)
    .bind(MAX_TRIES_PER_CODE)
    .bind(tries.shared.is_none())
    .execute(state.db.pool())
    .await?;
    if charged.rows_affected() == 0 {
        return Err(AppError::Authentication(
            "Too many attempts. Please request a new code.".to_string(),
        )
        .into());
    }

    // SECURITY: Use constant-time comparison to prevent timing attacks
    // An attacker could otherwise determine the correct code digit-by-digit
    if !constant_time_compare(&code, &stored_code) {
        warn!(email = %mask_email(&email), "Invalid login code");
        return Err(AppError::Authentication("Invalid code".to_string()).into());
    }

    // Spend the code. `used_at IS NULL` makes this the one place a code is
    // consumed: of two verifies racing on the same code, only the one whose
    // UPDATE lands goes on to mint a session (or a signup token).
    let consumed = sqlx::query(
        "UPDATE email_login_codes SET used_at = NOW() WHERE id = $1 AND used_at IS NULL",
    )
    .bind(code_id)
    .execute(state.db.pool())
    .await?;
    if consumed.rows_affected() == 0 {
        warn!(email = %mask_email(&email), "Login code was already used");
        return Err(AppError::Authentication(
            "Invalid or expired code. Please request a new one.".to_string(),
        )
        .into());
    }
    tries.succeeded().await?;

    // Check if organization exists
    match org_id {
        Some(existing_org_id) => {
            // The code's organization_id is not enough. Confirming or replacing
            // the billing email used to leave the old code working for its
            // remaining lifetime, and the system key it logged into stayed
            // active. Accept the org only while this address is still its
            // verified billing email. A soft-deleted org fails the same query.
            let org_login: Option<(Option<String>, Option<chrono::DateTime<Utc>>)> =
                sqlx::query_as(
                    "SELECT lower(billing_email), billing_email_verified_at \
                     FROM organizations WHERE id = $1 AND plan_tier <> 'deleted'",
                )
                .bind(&existing_org_id)
                .fetch_optional(state.db.pool())
                .await?;
            if !matches!(org_login, Some((Some(ref stored), Some(_))) if stored == &email) {
                warn!(
                    email = %mask_email(&email),
                    org_id = %existing_org_id,
                    "Rejecting email verify for an organization that no longer uses this address"
                );
                return Err(AppError::Authentication(
                    "Invalid or expired code. Please request a new one.".to_string(),
                )
                .into());
            }

            // Existing user - return login tokens
            let api_key_id = get_or_create_email_api_key(&state, &existing_org_id, &email).await?;

            let now = Utc::now();
            let access_expiration = state.settings.jwt.expiration_hours as i64;
            let refresh_expiration = access_expiration * 24;

            let sid = Uuid::new_v4().to_string();
            let access_claims = Claims {
                sub: existing_org_id.clone(),
                api_key_id: api_key_id.clone(),
                org_id: existing_org_id.clone(),
                iat: now.timestamp(),
                exp: (now + Duration::hours(access_expiration)).timestamp(),
                nbf: now.timestamp(),
                jti: Uuid::new_v4().to_string(),
                queues: vec!["*".to_string()],
                token_type: "access".to_string(),
                email: Some(email.clone()),
                sid: Some(sid.clone()),
            };

            let refresh_claims = Claims {
                sub: existing_org_id.clone(),
                api_key_id: api_key_id.clone(),
                org_id: existing_org_id.clone(),
                iat: now.timestamp(),
                exp: (now + Duration::hours(refresh_expiration)).timestamp(),
                nbf: now.timestamp(),
                jti: Uuid::new_v4().to_string(),
                queues: vec!["*".to_string()],
                token_type: "refresh".to_string(),
                email: Some(email.clone()),
                sid: Some(sid),
            };

            let access_token = EncodingKey::from_secret(state.settings.jwt.secret.as_bytes())
                .and_then(|key| encode(&Header::default(), &access_claims, &key))
                .map_err(|e| {
                    error!(error = %e, "Failed to encode access token");
                    AppError::Internal("Failed to generate token".to_string())
                })?;

            let refresh_token = EncodingKey::from_secret(state.settings.jwt.secret.as_bytes())
                .and_then(|key| encode(&Header::default(), &refresh_claims, &key))
                .map_err(|e| {
                    error!(error = %e, "Failed to encode refresh token");
                    AppError::Internal("Failed to generate token".to_string())
                })?;

            info!(email = %mask_email(&email), org_id = %existing_org_id, "Email login successful");

            Ok(Json(VerifyEmailResponse::Login(VerifyEmailLoginResponse {
                access_token,
                refresh_token,
                token_type: "Bearer".to_string(),
                expires_in: access_expiration * 3600,
                refresh_expires_in: refresh_expiration * 3600,
            })))
        }
        None => {
            // New user - return signup token
            let signup_token = generate_signup_token(&state, &email).await?;

            // Only a hint: the code proves the mailbox, but it must never link
            // the caller to an org whose address was never confirmed. A pending
            // billing email (a change of a verified one that waits for its code)
            // is just as unconfirmed.
            let (unverified_org_exists,): (bool,) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM organizations \
                 WHERE ((lower(billing_email) = $1 AND billing_email_verified_at IS NULL) \
                        OR lower(pending_billing_email) = $1) \
                   AND plan_tier <> 'deleted')",
            )
            .bind(&email)
            .fetch_one(state.db.pool())
            .await?;

            info!(email = %mask_email(&email), "Email verified, signup token issued");

            Ok(Json(VerifyEmailResponse::Signup(
                VerifyEmailSignupResponse {
                    signup_token,
                    email: email.clone(),
                    expires_in: 900, // 15 minutes
                    unverified_org_exists,
                },
            )))
        }
    }
}

/// The tries a login code is typed with, counted per address and client network.
struct LoginTries<'a> {
    counts: SignInCounts<'a>,
    own: Bucket,
    own_hour: Bucket,
    /// The tries of all networks at this address; `None` for a network that has
    /// signed in with it.
    shared: Option<Bucket>,
    signed_in: Bucket,
}

impl<'a> LoginTries<'a> {
    /// Count one try, or refuse it. A network over its own limits is not counted
    /// for the address, so one network cannot use up what is there for all.
    async fn spend(
        state: &'a AppState,
        email: &str,
        client_ip: &str,
    ) -> Result<Self, EmailCodeError> {
        let counts = SignInCounts::new(state);
        let own = counts.bucket("try", &[email, client_ip]);
        let own_hour = counts.bucket("try-hour", &[email, client_ip]);
        let signed_in = counts.bucket("signed-in", &[email, client_ip]);
        spend_or_refuse(
            &counts,
            &own,
            MAX_TRIES_PER_CLIENT,
            i64::from(CODE_VALIDITY_MINUTES) * MINUTE,
            "Too many attempts. Request a new code, or",
        )
        .await?;
        let this_hour = spend_or_refuse(
            &counts,
            &own_hour,
            MAX_TRIES_PER_CLIENT_PER_HOUR,
            HOUR,
            "Too many attempts. Please",
        )
        .await?;
        let shared = if counts.is_known(&signed_in).await? {
            None
        } else {
            let shared = counts.bucket("try-address", &[email]);
            let limit = if this_hour <= FIRST_TRIES {
                MAX_FIRST_TRIES_PER_ADDRESS
            } else {
                MAX_TRIES_PER_ADDRESS
            };
            spend_or_refuse(
                &counts,
                &shared,
                limit,
                HOUR,
                "Too many attempts for this address. Please",
            )
            .await?;
            Some(shared)
        };
        Ok(Self {
            counts,
            own,
            own_hour,
            shared,
            signed_in,
        })
    }

    /// The code was right: only wrong tries count, and this network belongs to
    /// the reader of the mailbox.
    async fn succeeded(self) -> Result<(), EmailCodeError> {
        self.counts.clear(&[&self.own, &self.own_hour]).await?;
        if let Some(shared) = &self.shared {
            self.counts.give_back(shared).await?;
        }
        self.counts.remember(&self.signed_in).await?;
        Ok(())
    }
}

/// The valid code of an address, as it was mailed.
struct CurrentCode {
    id: Uuid,
    code: String,
}

/// The code to mail to `email`: the valid one, with its time started afresh, or a
/// new one that replaces it.
///
/// One code is valid at a time, and asking for one again does not end it. A
/// stranger who asks for the address of somebody else therefore cannot take the
/// code away that its owner has just received. A billing-email code belongs to one
/// organization and is looked up for that one.
async fn current_code(
    state: &AppState,
    email: &str,
    purpose: CodePurpose,
    org_id: Option<&str>,
) -> AppResult<CurrentCode> {
    let is_confirmation = matches!(purpose, CodePurpose::BillingEmailVerification);
    let mut tx = state.db.pool().begin().await?;
    // Requests for one address take turns, on all servers.
    crate::api::middleware::limits::lock_resource(&mut tx, email, "email_code").await?;

    let valid: Option<(Uuid, String)> = sqlx::query_as(
        "UPDATE email_login_codes SET expires_at = NOW() + make_interval(mins => $5) \
         WHERE id = (SELECT id FROM email_login_codes \
                     WHERE email = $1 AND organization_id IS NOT DISTINCT FROM $2 \
                       AND code LIKE 'verify:%' = $3 AND code NOT LIKE 'signup:%' \
                       AND used_at IS NULL AND expires_at > NOW() \
                       AND created_at > NOW() - make_interval(mins => $6) \
                       AND attempts < $4 \
                     ORDER BY created_at DESC, id LIMIT 1) \
         RETURNING id, code",
    )
    .bind(email)
    .bind(org_id)
    .bind(is_confirmation)
    .bind(if is_confirmation {
        MAX_CODE_ATTEMPTS
    } else {
        MAX_TRIES_PER_CODE
    })
    .bind(CODE_VALIDITY_MINUTES)
    .bind(CODE_REUSE_MINUTES)
    .fetch_optional(&mut *tx)
    .await?;

    let (id, stored) = match valid {
        Some(valid) => valid,
        None => {
            let code: String = {
                let mut rng = rand::rng();
                format!("{:06}", rng.random_range(0..1000000))
            };
            let prefix = if is_confirmation {
                VERIFY_CODE_PREFIX
            } else {
                ""
            };
            sqlx::query_as(
                "INSERT INTO email_login_codes (email, code, organization_id, expires_at) \
                 VALUES ($1, $2, $3, NOW() + make_interval(mins => $4)) \
                 RETURNING id, code",
            )
            .bind(email)
            .bind(format!("{prefix}{code}"))
            .bind(org_id)
            .bind(CODE_VALIDITY_MINUTES)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    sqlx::query(
        "UPDATE email_login_codes SET used_at = NOW() \
         WHERE email = $1 AND id <> $2 AND used_at IS NULL AND expires_at > NOW() \
           AND code LIKE 'verify:%' = $3 AND code NOT LIKE 'signup:%' \
           AND (NOT $3 OR organization_id = $4)",
    )
    .bind(email)
    .bind(id)
    .bind(is_confirmation)
    .bind(org_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(CurrentCode {
        id,
        code: stored.trim_start_matches(VERIFY_CODE_PREFIX).to_string(),
    })
}

/// Signup token validity in minutes
const SIGNUP_TOKEN_VALIDITY_MINUTES: i64 = 15;

/// Generate a short-lived signup token for verified emails
async fn generate_signup_token(state: &AppState, email: &str) -> AppResult<String> {
    let token = Uuid::new_v4().to_string();
    let expires_at = Utc::now() + Duration::minutes(SIGNUP_TOKEN_VALIDITY_MINUTES);

    // Store in email_login_codes table with a special marker
    sqlx::query(
        r#"
        INSERT INTO email_login_codes (email, code, expires_at, used_at)
        VALUES ($1, $2, $3, NULL)
        "#,
    )
    .bind(email)
    .bind(format!("signup:{}", token))
    .bind(expires_at)
    .execute(state.db.pool())
    .await?;

    Ok(token)
}

/// Complete signup request
#[derive(Debug, Deserialize, Validate)]
pub struct CompleteSignupRequest {
    /// Signup token from email verification
    pub signup_token: String,
    /// Organization name
    #[validate(length(min = 3, max = 100, message = "Name must be 3-100 characters"))]
    pub name: String,
    /// Organization slug
    #[validate(length(min = 3, max = 50, message = "Slug must be 3-50 characters"))]
    pub slug: String,
}

/// Complete signup response
#[derive(Debug, Serialize)]
pub struct CompleteSignupResponse {
    /// The created organization
    pub organization: SignupOrganization,
    /// API key (only shown once!)
    pub api_key: String,
    /// Access token for immediate login
    pub access_token: String,
    /// Refresh token
    pub refresh_token: String,
    pub token_type: String,
    pub expires_in: i64,
}

/// Organization info in signup response
#[derive(Debug, Serialize)]
pub struct SignupOrganization {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub billing_email: String,
}

/// Gate for `POST /api/v1/auth/signup/complete`.
///
/// Matches `POST /organizations`: `EMAIL_SIGNUP_ENABLED=false` blocks the
/// email flow entirely; `REGISTRATION_MODE=closed` still allows it when
/// `X-Admin-Key` matches (the marketing site Pages Function does this).
fn authorize_email_signup(
    email_signup_enabled: bool,
    mode: &RegistrationMode,
    configured_admin_key: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> AppResult<()> {
    if !email_signup_enabled {
        return Err(AppError::Authorization(
            "Email signup is currently disabled".to_string(),
        ));
    }

    match mode {
        RegistrationMode::Open => Ok(()),
        RegistrationMode::Closed => {
            let provided = headers.get("X-Admin-Key").and_then(|v| v.to_str().ok());
            // An empty configured key must never match an empty header.
            match (configured_admin_key.filter(|key| !key.is_empty()), provided) {
                (Some(expected), Some(provided)) if constant_time_compare(expected, provided) => {
                    Ok(())
                }
                // Closed registration: the deployment's own website completes signup
                // (it holds the admin key). Say so, and that the verified signup
                // token was not consumed, instead of implying signup is off.
                (Some(_), _) => Err(AppError::Authorization(
                    "Signup on this deployment is completed through its website, not \
                     directly against the API. Your signup token was not used and stays \
                     valid until it expires."
                        .to_string(),
                )),
                (None, _) => Err(AppError::Authorization(
                    "Email signup is currently disabled and no admin key is configured."
                        .to_string(),
                )),
            }
        }
        RegistrationMode::Invite => Err(AppError::Authorization(
            "Invite-based registration is not yet implemented.".to_string(),
        )),
    }
}

/// The slug a website signup asks for, trimmed and lower-cased, or the reason
/// it is refused. `complete_signup` calls this before the signup token is
/// consumed, so a refused slug leaves the token valid for a retry.
///
/// The characters and hyphens accepted are those of `GET /organizations/check-slug`
/// (the website's pre-check), so those two rules do not turn a green check into
/// a failed signup. The length is checked before this function runs: the
/// signup request takes 3-50 characters as sent (`CompleteSignupRequest`), and
/// since 0.1.124 `check-slug` takes the same 3-50 after the trim
/// (`validate_signup_slug_length`, W9-R1), so a slug the website trims before
/// both calls gets the same answer from each.
///
/// The names in `RESERVED_SLUGS` are refused here as they are by
/// `POST /organizations`: a signup used to be able to take `admin`, `api` or
/// `dashboard`. `POST /organizations` also requires `SLUG_REGEX` (a leading
/// letter, no `--`); signup does not, because the website suggests slugs that
/// start with a digit (`3m-labs-x7k2q9`).
fn normalize_signup_slug(raw: &str) -> AppResult<String> {
    let slug = raw.to_lowercase().trim().to_string();
    // The request validator counts the slug as sent; padding could make a 1-2 character
    // (or empty) slug pass it, so the length is checked again after the trim.
    if !(3..=50).contains(&slug.chars().count()) {
        return Err(AppError::Validation(
            "Slug must be 3-50 characters".to_string(),
        ));
    }
    if !slug
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(AppError::Validation(
            "Slug can only contain lowercase letters, digits, and hyphens".to_string(),
        ));
    }
    if slug.starts_with('-') || slug.ends_with('-') {
        return Err(AppError::Validation(
            "Slug cannot start or end with a hyphen".to_string(),
        ));
    }
    if let Err(e) = crate::models::validate_slug_not_reserved(&slug) {
        return Err(AppError::Validation(
            e.message
                .map(|m| m.into_owned())
                .unwrap_or_else(|| "This slug is reserved and cannot be used".to_string()),
        ));
    }
    Ok(slug)
}

/// Complete signup with verified email
///
/// POST /api/v1/auth/signup/complete
pub async fn complete_signup(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    ValidatedJson(request): ValidatedJson<CompleteSignupRequest>,
) -> AppResult<(axum::http::StatusCode, Json<CompleteSignupResponse>)> {
    authorize_email_signup(
        state.settings.registration.email_signup_enabled,
        &state.settings.registration.mode,
        state.settings.registration.admin_api_key.as_deref(),
        &headers,
    )?;

    // Validate signup token
    let token_code = format!("signup:{}", request.signup_token);

    let signup_record: Option<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT id, email
        FROM email_login_codes
        WHERE code = $1 
          AND expires_at > NOW()
          AND used_at IS NULL
        "#,
    )
    .bind(&token_code)
    .fetch_optional(state.db.pool())
    .await?;

    let Some((record_id, email)) = signup_record else {
        return Err(AppError::Authentication(
            "Invalid or expired signup token. Please verify your email again.".to_string(),
        ));
    };

    // NOTE: the one-time token is consumed further below, only AFTER slug/duplicate
    // validation passes — burning it here meant a bad slug or a taken email/slug left
    // the user unable to retry without re-verifying their email.

    // Validate the slug (format and reserved names) before the token is consumed.
    let slug = normalize_signup_slug(&request.slug)?;

    // Check for duplicate email (race condition guard)
    let existing_email: Option<(String,)> = sqlx::query_as(VERIFIED_ORG_BY_EMAIL)
        .bind(&email)
        .fetch_optional(state.db.pool())
        .await?;

    if existing_email.is_some() {
        return Err(AppError::Conflict(
            "An account with this email already exists.".to_string(),
        ));
    }

    // Check for duplicate slug
    let existing_slug: Option<(String,)> =
        sqlx::query_as("SELECT id FROM organizations WHERE slug = $1")
            .bind(&slug)
            .fetch_optional(state.db.pool())
            .await?;

    if existing_slug.is_some() {
        return Err(AppError::Conflict(
            "This slug is already taken. Please choose another.".to_string(),
        ));
    }

    // The token is consumed inside the transaction below, after the org and its
    // key exist. Burning it here left a used token and no organization when the
    // insert failed (a slug taken between the check and the insert, for example).

    // Create organization with auto-generated webhook token
    let org_id = Uuid::new_v4().to_string();
    let now = Utc::now();

    // Generate a secure webhook token for incoming webhooks
    let webhook_token = generate_webhook_token();
    let initial_settings = serde_json::json!({
        "webhook_token": webhook_token
    });

    // Create API key. The organization row is inserted in the same transaction.
    let api_key_id = Uuid::new_v4().to_string();
    // Uses sp_ prefix (new standard); sk_ is legacy and only accepted for backward compatibility
    let raw_key = format!(
        "sp_{}_{}",
        if state.settings.server.environment == crate::config::Environment::Production {
            "live"
        } else {
            "test"
        },
        generate_api_key_string()
    );
    let key_prefix: String = raw_key.chars().take(8).collect();
    // Hash before the transaction so bcrypt does not hold the connection.
    let key_hash = crate::api::middleware::bcrypt_gate::hash(&raw_key).await?;
    let lookup_hash = crate::models::api_key_lookup_hash(&raw_key);

    let mut tx = state.db.pool().begin().await?;
    sqlx::query(
        r#"
        INSERT INTO organizations (id, name, slug, plan_tier, billing_email, billing_email_verified_at, settings, created_at, updated_at)
        VALUES ($1, $2, $3, $7, $4, $6, $5, $6, $6)
        "#,
    )
    .bind(&org_id)
    .bind(&request.name)
    .bind(&slug)
    .bind(&email)
    .bind(&initial_settings)
    .bind(now)
    // DEFAULT_PLAN_TIER (free unless the install sets another plan).
    .bind(&state.settings.registration.default_plan_tier)
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        if crate::api::handlers::organizations::is_login_email_conflict(&e) {
            AppError::Conflict("An account with this email already exists.".to_string())
        } else if e.to_string().contains("duplicate key") {
            AppError::Conflict("Organization creation failed due to conflict".to_string())
        } else {
            AppError::Database(e)
        }
    })?;

    sqlx::query(
        r#"
        INSERT INTO api_keys (id, organization_id, key_hash, key_prefix, name, queues, is_active, created_at, lookup_hash)
        VALUES ($1, $2, $3, $4, 'Initial Admin Key', ARRAY['*'], TRUE, $5, $6)
        "#,
    )
    .bind(&api_key_id)
    .bind(&org_id)
    .bind(&key_hash)
    .bind(&key_prefix)
    .bind(now)
    .bind(&lookup_hash)
    .execute(&mut *tx)
    .await?;

    // Conditional update blocks a concurrent double-use. Failure rolls the org
    // and the key back, and a failed insert above never reaches this update.
    let consumed: Option<(Uuid,)> = sqlx::query_as(
        "UPDATE email_login_codes SET used_at = NOW() WHERE id = $1 AND used_at IS NULL RETURNING id",
    )
    .bind(record_id)
    .fetch_optional(&mut *tx)
    .await?;
    if consumed.is_none() {
        return Err(AppError::Authentication(
            "Invalid or expired signup token. Please verify your email again.".to_string(),
        ));
    }
    tx.commit().await?;

    // Generate JWT tokens
    let access_expiration = state.settings.jwt.expiration_hours as i64;

    let sid = Uuid::new_v4().to_string();
    let access_claims = Claims {
        sub: org_id.clone(),
        api_key_id: api_key_id.clone(),
        org_id: org_id.clone(),
        iat: now.timestamp(),
        exp: (now + Duration::hours(access_expiration)).timestamp(),
        nbf: now.timestamp(),
        jti: Uuid::new_v4().to_string(),
        queues: vec!["*".to_string()],
        token_type: "access".to_string(),
        email: Some(email.clone()),
        sid: Some(sid.clone()),
    };

    let refresh_claims = Claims {
        sub: org_id.clone(),
        api_key_id: api_key_id.clone(),
        org_id: org_id.clone(),
        iat: now.timestamp(),
        exp: (now + Duration::hours(access_expiration * 24)).timestamp(),
        nbf: now.timestamp(),
        jti: Uuid::new_v4().to_string(),
        queues: vec!["*".to_string()],
        token_type: "refresh".to_string(),
        email: Some(email.clone()),
        sid: Some(sid),
    };

    let access_token = EncodingKey::from_secret(state.settings.jwt.secret.as_bytes())
        .and_then(|key| encode(&Header::default(), &access_claims, &key))
        .map_err(|e| {
            error!(error = %e, "Failed to encode access token");
            AppError::Internal("Failed to generate token".to_string())
        })?;

    let refresh_token = EncodingKey::from_secret(state.settings.jwt.secret.as_bytes())
        .and_then(|key| encode(&Header::default(), &refresh_claims, &key))
        .map_err(|e| {
            error!(error = %e, "Failed to encode refresh token");
            AppError::Internal("Failed to generate token".to_string())
        })?;

    info!(email = %mask_email(&email), org_id = %org_id, "Signup completed");

    Ok((
        axum::http::StatusCode::CREATED,
        Json(CompleteSignupResponse {
            organization: SignupOrganization {
                id: org_id,
                name: request.name,
                slug,
                billing_email: email,
            },
            api_key: raw_key,
            access_token,
            refresh_token,
            token_type: "Bearer".to_string(),
            expires_in: access_expiration * 3600,
        }),
    ))
}

/// Generate a secure random API key string
fn generate_api_key_string() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes);
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
}

/// Generate a secure webhook token for incoming webhooks
fn generate_webhook_token() -> String {
    use rand::RngExt;
    let mut rng = rand::rng();
    let mut bytes = [0u8; 24]; // 24 bytes = 32 base64 chars
    rng.fill(&mut bytes);
    format!(
        "whk_{}",
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
    )
}

/// What a one-time code e-mail is for; only the wording differs.
#[derive(Debug, Clone, Copy)]
enum CodePurpose {
    Login,
    BillingEmailVerification,
}

async fn send_code_email(
    state: &AppState,
    email: &str,
    code: &str,
    purpose: CodePurpose,
) -> AppResult<()> {
    let (subject, explanation, label) = match purpose {
        CodePurpose::Login => ("Your Spooled Cloud Login Code", None, "Your login code is"),
        CodePurpose::BillingEmailVerification => (
            "Confirm your Spooled Cloud billing email",
            Some(
                "Someone set this address as the billing email of a Spooled Cloud \
                 organization. If that was you, enter this code in the dashboard to confirm \
                 it. Confirming also lets you log in to that organization with this address.",
            ),
            "Your confirmation code is",
        ),
    };
    let intro = match explanation {
        Some(text) => format!("{text}\n\n{label}"),
        None => label.to_string(),
    };
    let html_explanation = explanation
        .map(|text| format!("<p>{text}</p>"))
        .unwrap_or_default();
    let body = format!(
        r#"Hi,

{}: {}

This code will expire in {} minutes.

If you didn't request this code, you can safely ignore this email.

Best,
The Spooled Cloud Team"#,
        intro, code, CODE_VALIDITY_MINUTES
    );

    let html_body = format!(
        r#"<!DOCTYPE html>
<html>
<head><meta charset="UTF-8"></head>
<body style="font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; max-width: 600px; margin: 0 auto; padding: 20px;">
    <div style="text-align: center; margin-bottom: 30px;">
        <h1 style="color: #10b981; margin: 0;">Spooled Cloud</h1>
    </div>
    <p>Hi,</p>
    {}
    <p>{}:</p>
    <div style="text-align: center; margin: 30px 0;">
        <span style="font-size: 32px; font-weight: bold; letter-spacing: 8px; background: #f3f4f6; padding: 16px 32px; border-radius: 8px; font-family: monospace;">{}</span>
    </div>
    <p style="color: #6b7280; font-size: 14px;">This code will expire in {} minutes.</p>
    <p style="color: #6b7280; font-size: 14px;">If you didn't request this code, you can safely ignore this email.</p>
    <hr style="border: none; border-top: 1px solid #e5e7eb; margin: 30px 0;">
    <p style="color: #9ca3af; font-size: 12px; text-align: center;">
        Spooled Cloud - Distributed Job Queue
    </p>
</body>
</html>"#,
        html_explanation, label, code, CODE_VALIDITY_MINUTES
    );

    match state.settings.email.provider {
        EmailProvider::Console => {
            // Development: log to console
            info!(
                email = %email,
                code = %code,
                "LOGIN CODE EMAIL (console mode - not sent)"
            );
            println!("\n========== LOGIN CODE EMAIL ==========");
            println!("To: {}", email);
            println!("Subject: {}", subject);
            println!("Code: {}", code);
            println!("=======================================\n");
        }
        EmailProvider::Resend => {
            send_via_resend(state, email, subject, &body, &html_body).await?;
        }
        EmailProvider::Sendgrid => {
            send_via_sendgrid(state, email, subject, &body, &html_body).await?;
        }
        EmailProvider::Postmark => {
            send_via_postmark(state, email, subject, &body, &html_body).await?;
        }
        EmailProvider::Smtp => {
            send_via_smtp(state, email, subject, &body, &html_body).await?;
        }
    }

    Ok(())
}

/// Send email via Resend
async fn send_via_resend(
    state: &AppState,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    let api_key =
        state.settings.email.api_key.as_ref().ok_or_else(|| {
            AppError::Internal("EMAIL_API_KEY not configured for Resend".to_string())
        })?;

    let client = reqwest::Client::new();
    let response = client
        .post("https://api.resend.com/emails")
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&serde_json::json!({
            "from": format!("{} <{}>", state.settings.email.from_name, state.settings.email.from_address),
            "to": [to],
            "subject": subject,
            "text": text,
            "html": html
        }))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email: {}", e)))?;

    if !response.status().is_success() {
        let error = response.text().await.unwrap_or_default();
        error!(error = %error, "Resend email failed");
        return Err(AppError::Internal("Failed to send email".to_string()));
    }

    Ok(())
}

/// Send email via SendGrid
async fn send_via_sendgrid(
    state: &AppState,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    let api_key = state.settings.email.api_key.as_ref().ok_or_else(|| {
        AppError::Internal("EMAIL_API_KEY not configured for SendGrid".to_string())
    })?;

    let client = reqwest::Client::new();
    let response = client
        .post("https://api.sendgrid.com/v3/mail/send")
        .header("Authorization", format!("Bearer {}", api_key))
        .json(&serde_json::json!({
            "personalizations": [{
                "to": [{"email": to}]
            }],
            "from": {
                "email": state.settings.email.from_address,
                "name": state.settings.email.from_name
            },
            "subject": subject,
            "content": [
                {"type": "text/plain", "value": text},
                {"type": "text/html", "value": html}
            ]
        }))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email: {}", e)))?;

    if !response.status().is_success() {
        let error = response.text().await.unwrap_or_default();
        error!(error = %error, "SendGrid email failed");
        return Err(AppError::Internal("Failed to send email".to_string()));
    }

    Ok(())
}

/// Send email via Postmark
async fn send_via_postmark(
    state: &AppState,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    let api_key = state.settings.email.api_key.as_ref().ok_or_else(|| {
        AppError::Internal("EMAIL_API_KEY not configured for Postmark".to_string())
    })?;

    let client = reqwest::Client::new();
    let response = client
        .post("https://api.postmarkapp.com/email")
        .header("X-Postmark-Server-Token", api_key)
        .header("Accept", "application/json")
        .json(&serde_json::json!({
            "From": format!("{} <{}>", state.settings.email.from_name, state.settings.email.from_address),
            "To": to,
            "Subject": subject,
            "TextBody": text,
            "HtmlBody": html
        }))
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email: {}", e)))?;

    if !response.status().is_success() {
        let error = response.text().await.unwrap_or_default();
        error!(error = %error, "Postmark email failed");
        return Err(AppError::Internal("Failed to send email".to_string()));
    }

    Ok(())
}

/// Send email via SMTP (using lettre)
async fn send_via_smtp(
    state: &AppState,
    to: &str,
    subject: &str,
    text: &str,
    html: &str,
) -> AppResult<()> {
    use lettre::{
        message::{header::ContentType, Mailbox, MultiPart, SinglePart},
        transport::smtp::authentication::Credentials,
        AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    };

    let smtp_host = state
        .settings
        .email
        .smtp_host
        .as_ref()
        .ok_or_else(|| AppError::Internal("SMTP_HOST not configured".to_string()))?;

    let smtp_port = state.settings.email.smtp_port.unwrap_or(587);

    let from_mailbox: Mailbox = format!(
        "{} <{}>",
        state.settings.email.from_name, state.settings.email.from_address
    )
    .parse()
    .map_err(|e| AppError::Internal(format!("Invalid from address: {}", e)))?;

    let to_mailbox: Mailbox = to
        .parse()
        .map_err(|e| AppError::Internal(format!("Invalid to address: {}", e)))?;

    let email = Message::builder()
        .from(from_mailbox)
        .to(to_mailbox)
        .subject(subject)
        .multipart(
            MultiPart::alternative()
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_PLAIN)
                        .body(text.to_string()),
                )
                .singlepart(
                    SinglePart::builder()
                        .header(ContentType::TEXT_HTML)
                        .body(html.to_string()),
                ),
        )
        .map_err(|e| AppError::Internal(format!("Failed to build email: {}", e)))?;

    // Build SMTP transport
    let transport = if let (Some(username), Some(password)) = (
        state.settings.email.smtp_username.as_ref(),
        state.settings.email.smtp_password.as_ref(),
    ) {
        let creds = Credentials::new(username.clone(), password.clone());
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(smtp_host)
            .map_err(|e| AppError::Internal(format!("Failed to create SMTP transport: {}", e)))?
            .port(smtp_port)
            .credentials(creds)
            .build()
    } else {
        // No auth
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(smtp_host)
            .map_err(|e| AppError::Internal(format!("Failed to create SMTP transport: {}", e)))?
            .port(smtp_port)
            .build()
    };

    transport
        .send(email)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to send email via SMTP: {}", e)))?;

    info!(to = %to, "Email sent via SMTP");

    Ok(())
}

/// Get or create API key for email login
///
/// The key is a system key (`is_system`): the customer never created it, so it
/// does not count toward `max_api_keys`, and it is looked up by that flag rather
/// than by its name, which a customer key may share.
async fn get_or_create_email_api_key(
    state: &AppState,
    org_id: &str,
    email: &str,
) -> AppResult<String> {
    // Check for existing email-based API key
    let existing: Option<(String,)> = sqlx::query_as(
        r#"
        SELECT id FROM api_keys
        WHERE organization_id = $1
          AND is_system = TRUE
          AND is_active = TRUE
          -- Not one that was narrowed when that was still allowed: its sessions
          -- could not manage the organization.
          AND expires_at IS NULL
          AND rate_limit IS NULL
          AND (queues = '{}' OR '*' = ANY(queues))
        ORDER BY created_at, id
        LIMIT 1
        "#,
    )
    .bind(org_id)
    .fetch_optional(state.db.pool())
    .await?;

    if let Some((id,)) = existing {
        return Ok(id);
    }

    // Create new API key
    let key_id = Uuid::new_v4().to_string();
    let now = Utc::now();

    // Generate a random key (we won't expose it, just for internal use)
    // Uses sp_ prefix (new standard)
    let raw_key = format!("sp_email_{}", Uuid::new_v4().to_string().replace('-', ""));
    let key_hash = crate::api::middleware::bcrypt_gate::hash_for_sign_in(&raw_key)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to hash key: {}", e)))?;
    let key_prefix = raw_key.chars().take(8).collect::<String>();
    let lookup_hash = crate::models::api_key_lookup_hash(&raw_key);

    sqlx::query(
        r#"
        INSERT INTO api_keys (id, organization_id, name, key_hash, key_prefix, queues, is_active, created_at, lookup_hash, is_system)
        VALUES ($1, $2, 'Email Login', $3, $4, ARRAY['*'], TRUE, $5, $6, TRUE)
        "#,
    )
    .bind(&key_id)
    .bind(org_id)
    .bind(&key_hash)
    .bind(&key_prefix)
    .bind(now)
    .bind(&lookup_hash)
    .execute(state.db.pool())
    .await?;

    info!(
        org_id = %org_id,
        email = %mask_email(email),
        "Created API key for email login"
    );

    Ok(key_id)
}

/// Constant-time string comparison to prevent timing attacks
fn constant_time_compare(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;

    // If lengths differ, the values are definitely different
    // But we still do constant-time work to not leak the length difference
    let len_eq = a.len() == b.len();

    // Pad shorter string to match longer one (constant time padding)
    let max_len = a.len().max(b.len());
    let a_bytes: Vec<u8> = a
        .bytes()
        .chain(std::iter::repeat(0u8))
        .take(max_len)
        .collect();
    let b_bytes: Vec<u8> = b
        .bytes()
        .chain(std::iter::repeat(0u8))
        .take(max_len)
        .collect();

    // Constant-time byte comparison
    let bytes_eq = a_bytes.ct_eq(&b_bytes).into();

    // Both length and content must match
    len_eq && bytes_eq
}

/// Billing-email verification state returned by both verification routes.
#[derive(Debug, Serialize)]
pub struct BillingEmailVerificationResponse {
    /// `code_sent` after a code went out, `verified` once the address is proven.
    pub status: String,
    /// Masked address the code was sent to (only with `code_sent`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_sent_to: Option<String>,
}

/// Request body for `POST /organizations/billing-email/verify`.
#[derive(Debug, Deserialize, Validate)]
pub struct VerifyBillingEmailRequest {
    #[validate(length(equal = 6, message = "Code must be 6 digits"))]
    pub code: String,
}

/// The address the confirmation flow works on, for live orgs only, and whether
/// it is verified already: a pending billing-email change when there is one
/// (never verified: verifying it is what moves it into `billing_email`), else
/// the billing email itself.
async fn billing_email_to_verify(
    state: &AppState,
    org_id: &str,
) -> AppResult<(Option<String>, bool)> {
    type Row = (
        Option<String>,
        Option<chrono::DateTime<Utc>>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT billing_email, billing_email_verified_at, pending_billing_email \
         FROM organizations WHERE id = $1 AND plan_tier <> 'deleted'",
    )
    .bind(org_id)
    .fetch_optional(state.db.pool())
    .await?;
    let Some((email, verified_at, pending)) = row else {
        return Err(AppError::NotFound("Organization not found".to_string()));
    };
    let normalize = |e: String| crate::api::handlers::organizations::normalize_billing_email(&e);
    Ok(match pending {
        Some(pending) => (Some(normalize(pending)), false),
        None => (email.map(normalize), verified_at.is_some()),
    })
}

fn verified_response() -> Json<BillingEmailVerificationResponse> {
    Json(BillingEmailVerificationResponse {
        status: "verified".to_string(),
        email_sent_to: None,
    })
}

/// Send a confirmation code to the organization's pending billing-email
/// change, or else to its unverified billing email.
///
/// POST /api/v1/organizations/billing-email/verification
///
/// Until the address is confirmed, email login does not resolve the
/// organization by it (see `VERIFIED_ORG_BY_EMAIL`); a pending change leaves
/// the verified address in place meanwhile.
pub async fn start_billing_email_verification(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<crate::models::ApiKeyContext>,
    PeerAddr(peer): PeerAddr,
    headers: axum::http::HeaderMap,
) -> Result<Json<BillingEmailVerificationResponse>, EmailCodeError> {
    crate::api::handlers::require_unrestricted_key(&ctx, "verify the billing email")?;

    let (email, verified) = billing_email_to_verify(&state, &ctx.organization_id).await?;
    let Some(email) = email else {
        return Err(AppError::BadRequest(
            "Set a billing email on the organization before verifying it".to_string(),
        )
        .into());
    };
    if verified {
        return Ok(verified_response());
    }
    // No duplicate check here: a 409 before the code is sent would tell any
    // API key holder which addresses have an account (email enumeration). The
    // code goes to the address either way, and `verify_billing_email` refuses
    // a duplicate once the code proves the caller reads that mailbox.

    // Limits of its own, per organization and per client: any key holder can enter
    // any address, so counting for the address would take from its owner's login.
    let counts = SignInCounts::new(&state);
    let client_ip = extract_client_ip(&state, &headers, peer);
    let buckets = [
        (
            counts.bucket("confirm-client", &[&client_ip]),
            MAX_CONFIRMATIONS_PER_CLIENT,
        ),
        (
            counts.bucket("confirm-org", &[&ctx.organization_id]),
            MAX_CONFIRMATIONS_PER_ORG,
        ),
    ];
    for (bucket, limit) in &buckets {
        spend_or_refuse(
            &counts,
            bucket,
            *limit,
            HOUR,
            "Too many confirmation codes requested. Please",
        )
        .await?;
    }

    let purpose = CodePurpose::BillingEmailVerification;
    let code = current_code(&state, &email, purpose, Some(&ctx.organization_id)).await?;
    if let Err(e) = send_code_email(&state, &email, &code.code, purpose).await {
        // An undelivered code must not count against the hourly limits.
        for (bucket, _) in &buckets {
            counts.give_back(bucket).await?;
        }
        return Err(e.into());
    }
    counts.prune().await;

    let masked = mask_email(&email);
    info!(org_id = %ctx.organization_id, email = %masked, "Billing email confirmation code sent");
    Ok(Json(BillingEmailVerificationResponse {
        status: "code_sent".to_string(),
        email_sent_to: Some(masked),
    }))
}

/// Confirm the organization's billing email (or its pending change, which then
/// becomes the verified billing email) with the code sent to it.
///
/// POST /api/v1/organizations/billing-email/verify
pub async fn verify_billing_email(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<crate::models::ApiKeyContext>,
    ValidatedJson(request): ValidatedJson<VerifyBillingEmailRequest>,
) -> Result<Json<BillingEmailVerificationResponse>, EmailCodeError> {
    crate::api::handlers::require_unrestricted_key(&ctx, "verify the billing email")?;

    let (email, verified) = billing_email_to_verify(&state, &ctx.organization_id).await?;
    let Some(email) = email else {
        return Err(AppError::BadRequest(
            "The organization has no billing email to verify".to_string(),
        )
        .into());
    };
    if verified {
        return Ok(verified_response());
    }

    // Codes are bound to the address they were sent to: changing the billing
    // email again makes earlier codes useless.
    let valid: Option<(Uuid, String)> = sqlx::query_as(
        r#"
        SELECT id, code
        FROM email_login_codes
        WHERE email = $1
          AND organization_id = $2
          AND code LIKE 'verify:%'
          AND expires_at > NOW()
          AND used_at IS NULL
        ORDER BY created_at DESC, id
        LIMIT 1
        "#,
    )
    .bind(&email)
    .bind(&ctx.organization_id)
    .fetch_optional(state.db.pool())
    .await?;

    // 400, not 401: this route is authenticated, and clients treat a 401 as an
    // expired session (the dashboard refreshes and replays the request, which
    // spent a second attempt on the same wrong code, or logged the user out).
    let invalid = || AppError::BadRequest("Invalid or expired code".to_string());
    let Some((code_id, stored)) = valid else {
        return Err(invalid().into());
    };

    let charged = sqlx::query(
        "UPDATE email_login_codes SET attempts = attempts + 1 \
         WHERE id = $1 AND used_at IS NULL AND attempts < $2",
    )
    .bind(code_id)
    .bind(MAX_CODE_ATTEMPTS)
    .execute(state.db.pool())
    .await?;
    if charged.rows_affected() == 0 {
        return Err(AppError::BadRequest(
            "Too many attempts. Please request a new code.".to_string(),
        )
        .into());
    }
    // Every organization gets its own code, so guesses are bounded per address too:
    // whoever guesses one could sign up others' addresses as theirs.
    let counts = SignInCounts::new(&state);
    let tries = counts.bucket("confirm-try", &[&email]);
    spend_or_refuse(
        &counts,
        &tries,
        MAX_CONFIRMATION_TRIES_PER_ADDRESS,
        HOUR,
        "Too many attempts for this address. Please",
    )
    .await?;
    let submitted = format!("{VERIFY_CODE_PREFIX}{}", request.code.trim());
    if !constant_time_compare(&submitted, &stored) {
        return Err(invalid().into());
    }
    counts.give_back(&tries).await?;

    sqlx::query("UPDATE email_login_codes SET used_at = NOW() WHERE id = $1")
        .bind(code_id)
        .execute(state.db.pool())
        .await?;

    let taken =
        || AppError::Conflict("Another account already uses this billing email".to_string());
    if crate::api::handlers::organizations::billing_email_taken(
        state.db.pool(),
        &email,
        Some(&ctx.organization_id),
    )
    .await?
    {
        return Err(taken().into());
    }

    // Only verify the address the code was sent to: if the email changed in the
    // meantime, nothing is updated and the caller has to start over. A verified
    // pending change replaces the old billing email, which stops being an
    // email-login identity only now. The update and the revoke share a
    // transaction so a failed revoke does not leave the new address in place
    // with the old login still working.
    let mut tx = state.db.pool().begin().await?;
    let previous: Option<(Option<String>,)> =
        sqlx::query_as("SELECT billing_email FROM organizations WHERE id = $1")
            .bind(&ctx.organization_id)
            .fetch_optional(&mut *tx)
            .await?;
    let updated = sqlx::query(
        "UPDATE organizations \
         SET billing_email = $2, billing_email_verified_at = NOW(), \
             pending_billing_email = NULL, updated_at = NOW() \
         WHERE id = $1 \
           AND (lower(pending_billing_email) = $2 \
                OR (pending_billing_email IS NULL \
                    AND lower(billing_email) = $2 \
                    AND billing_email_verified_at IS NULL))",
    )
    .bind(&ctx.organization_id)
    .bind(&email)
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        if crate::api::handlers::organizations::is_login_email_conflict(&e) {
            taken()
        } else {
            AppError::Database(e)
        }
    })?;
    if updated.rows_affected() == 0 {
        return Err(invalid().into());
    }
    let mut revoked_hashes = Vec::new();
    if let Some((Some(old),)) = previous {
        if old.to_lowercase() != email {
            revoked_hashes =
                revoke_email_login_identity(&mut tx, &ctx.organization_id, &old).await?;
        }
    }
    tx.commit().await?;
    if let Some(cache) = state.cache.as_ref() {
        for hash in &revoked_hashes {
            crate::api::handlers::api_keys::invalidate_api_key_cache(cache, hash).await;
        }
    }

    info!(org_id = %ctx.organization_id, email = %mask_email(&email), "Billing email verified");
    Ok(verified_response())
}

/// Burn unused login codes for `old_email` and deactivate the email-login
/// system key. Called in the same transaction as the billing-email change:
/// the next login creates a new system key, and a code issued for the old
/// address can no longer mint a session. Returns the deactivated key hashes
/// so the caller can drop them from the auth cache after commit.
pub(crate) async fn revoke_email_login_identity(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: &str,
    old_email: &str,
) -> AppResult<Vec<String>> {
    sqlx::query(
        "UPDATE email_login_codes SET used_at = NOW() \
         WHERE organization_id = $1 \
           AND lower(email) = lower($2) \
           AND used_at IS NULL \
           AND code NOT LIKE 'verify:%' \
           AND code NOT LIKE 'signup:%'",
    )
    .bind(org_id)
    .bind(old_email)
    .execute(&mut **tx)
    .await?;

    let hashes: Vec<(String,)> = sqlx::query_as(
        "UPDATE api_keys SET is_active = FALSE \
         WHERE organization_id = $1 AND is_system AND is_active \
         RETURNING key_hash",
    )
    .bind(org_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(hashes.into_iter().map(|(hash,)| hash).collect())
}

/// Mask email for privacy in logs and responses
fn mask_email(email: &str) -> String {
    let parts: Vec<&str> = email.split('@').collect();
    if parts.len() != 2 {
        return "***@***".to_string();
    }

    let local = parts[0];
    let domain = parts[1];

    let masked_local = if local.len() <= 2 {
        "*".repeat(local.len())
    } else {
        format!("{}***{}", &local[..1], &local[local.len() - 1..])
    };

    format!("{}@{}", masked_local, domain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use validator::Validate;

    #[test]
    fn test_mask_email() {
        assert_eq!(mask_email("john@example.com"), "j***n@example.com");
        assert_eq!(mask_email("ab@example.com"), "**@example.com");
        assert_eq!(mask_email("a@test.com"), "*@test.com");
        assert_eq!(mask_email("test.user@company.co"), "t***r@company.co");
    }

    #[test]
    fn test_mask_email_invalid() {
        assert_eq!(mask_email("invalid"), "***@***");
        assert_eq!(mask_email(""), "***@***");
    }

    #[test]
    fn test_mask_email_edge_cases() {
        // Three character local part
        assert_eq!(mask_email("abc@example.com"), "a***c@example.com");
        // Email with dots
        assert_eq!(mask_email("first.last@domain.com"), "f***t@domain.com");
        // Email with plus sign
        assert_eq!(mask_email("user+tag@gmail.com"), "u***g@gmail.com");
    }

    #[test]
    fn test_start_email_login_request_validation() {
        // Valid email
        let valid = StartEmailLoginRequest {
            email: "test@example.com".to_string(),
            turnstile_token: None,
        };
        assert!(valid.validate().is_ok());

        // Invalid email
        let invalid = StartEmailLoginRequest {
            email: "not-an-email".to_string(),
            turnstile_token: None,
        };
        assert!(invalid.validate().is_err());

        // Empty email
        let empty = StartEmailLoginRequest {
            email: "".to_string(),
            turnstile_token: None,
        };
        assert!(empty.validate().is_err());
    }

    #[test]
    fn test_verify_email_login_request_validation() {
        // Valid request
        let valid = VerifyEmailLoginRequest {
            email: "test@example.com".to_string(),
            code: "123456".to_string(),
        };
        assert!(valid.validate().is_ok());

        // Invalid email
        let invalid_email = VerifyEmailLoginRequest {
            email: "invalid".to_string(),
            code: "123456".to_string(),
        };
        assert!(invalid_email.validate().is_err());

        // Code too short
        let short_code = VerifyEmailLoginRequest {
            email: "test@example.com".to_string(),
            code: "12345".to_string(),
        };
        assert!(short_code.validate().is_err());

        // Code too long
        let long_code = VerifyEmailLoginRequest {
            email: "test@example.com".to_string(),
            code: "1234567".to_string(),
        };
        assert!(long_code.validate().is_err());
    }

    #[test]
    fn test_start_email_login_response_serialization() {
        let response = StartEmailLoginResponse {
            message: "Code sent".to_string(),
            email_sent_to: "t***t@example.com".to_string(),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("Code sent"));
        assert!(json.contains("t***t@example.com"));
    }

    #[test]
    fn test_verify_email_login_response_serialization() {
        let response = VerifyEmailLoginResponse {
            access_token: "eyJ...".to_string(),
            refresh_token: "eyJ...".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
            refresh_expires_in: 2592000,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("Bearer"));
        assert!(json.contains("access_token"));
        assert!(json.contains("refresh_token"));
        assert!(json.contains("86400"));
    }

    #[test]
    fn test_claims_serialization() {
        let claims = Claims {
            sub: "org-123".to_string(),
            api_key_id: "key-456".to_string(),
            org_id: "org-123".to_string(),
            iat: 1700000000,
            exp: 1700003600,
            nbf: 1700000000,
            jti: "jti-789".to_string(),
            queues: vec!["*".to_string()],
            token_type: "access".to_string(),
            email: Some("test@example.com".to_string()),
            sid: None,
        };

        let json = serde_json::to_string(&claims).unwrap();
        assert!(json.contains("org-123"));
        assert!(json.contains("test@example.com"));
        assert!(json.contains("access"));

        // Deserialize back
        let decoded: Claims = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.sub, claims.sub);
        assert_eq!(decoded.email, claims.email);
    }

    #[test]
    fn test_claims_without_email() {
        let claims = Claims {
            sub: "org-123".to_string(),
            api_key_id: "key-456".to_string(),
            org_id: "org-123".to_string(),
            iat: 1700000000,
            exp: 1700003600,
            nbf: 1700000000,
            jti: "jti-789".to_string(),
            queues: vec!["emails".to_string()],
            token_type: "access".to_string(),
            email: None,
            sid: None,
        };

        let json = serde_json::to_string(&claims).unwrap();
        // Should still serialize without email
        assert!(json.contains("org-123"));

        let decoded: Claims = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.email, None);
    }

    #[test]
    fn test_check_email_request_validation() {
        // Valid email
        let valid = CheckEmailRequest {
            email: "test@example.com".to_string(),
        };
        assert!(valid.validate().is_ok());

        // Invalid email
        let invalid = CheckEmailRequest {
            email: "not-an-email".to_string(),
        };
        assert!(invalid.validate().is_err());

        // Empty email
        let empty = CheckEmailRequest {
            email: "".to_string(),
        };
        assert!(empty.validate().is_err());
    }

    #[test]
    fn test_check_email_response_serialization() {
        // Email exists
        let exists_response = CheckEmailResponse {
            available: false,
            exists: true,
            signup_enabled: true,
        };
        let json = serde_json::to_string(&exists_response).unwrap();
        assert!(json.contains("\"available\":false"));
        assert!(json.contains("\"exists\":true"));
        assert!(json.contains("\"signup_enabled\":true"));

        // Email available
        let available_response = CheckEmailResponse {
            available: true,
            exists: false,
            signup_enabled: false,
        };
        let json = serde_json::to_string(&available_response).unwrap();
        assert!(json.contains("\"available\":true"));
        assert!(json.contains("\"exists\":false"));
        assert!(json.contains("\"signup_enabled\":false"));
    }

    #[test]
    fn test_verify_email_signup_response_serialization() {
        let response = VerifyEmailSignupResponse {
            signup_token: "abc123-token".to_string(),
            email: "test@example.com".to_string(),
            expires_in: 900,
            unverified_org_exists: false,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("abc123-token"));
        assert!(json.contains("test@example.com"));
        assert!(json.contains("900"));
    }

    #[test]
    fn test_verify_email_response_login_variant() {
        let login_response = VerifyEmailResponse::Login(VerifyEmailLoginResponse {
            access_token: "access-token".to_string(),
            refresh_token: "refresh-token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
            refresh_expires_in: 2592000,
        });

        let json = serde_json::to_string(&login_response).unwrap();
        assert!(json.contains("\"type\":\"login\""));
        assert!(json.contains("access-token"));
        assert!(json.contains("Bearer"));
    }

    #[test]
    fn test_verify_email_response_signup_variant() {
        let signup_response = VerifyEmailResponse::Signup(VerifyEmailSignupResponse {
            signup_token: "signup-token-123".to_string(),
            email: "new@user.com".to_string(),
            expires_in: 900,
            unverified_org_exists: false,
        });

        let json = serde_json::to_string(&signup_response).unwrap();
        assert!(json.contains("\"type\":\"signup\""));
        assert!(json.contains("signup-token-123"));
        assert!(json.contains("new@user.com"));
    }

    #[test]
    fn test_complete_signup_request_validation() {
        // Valid request
        let valid = CompleteSignupRequest {
            signup_token: "abc123".to_string(),
            name: "My Company".to_string(),
            slug: "my-company".to_string(),
        };
        assert!(valid.validate().is_ok());

        // Name too short
        let short_name = CompleteSignupRequest {
            signup_token: "abc123".to_string(),
            name: "ab".to_string(),
            slug: "my-company".to_string(),
        };
        assert!(short_name.validate().is_err());

        // Slug too short
        let short_slug = CompleteSignupRequest {
            signup_token: "abc123".to_string(),
            name: "My Company".to_string(),
            slug: "ab".to_string(),
        };
        assert!(short_slug.validate().is_err());

        // Name too long (over 100 chars)
        let long_name = CompleteSignupRequest {
            signup_token: "abc123".to_string(),
            name: "a".repeat(101),
            slug: "my-company".to_string(),
        };
        assert!(long_name.validate().is_err());

        // Slug too long (over 50 chars)
        let long_slug = CompleteSignupRequest {
            signup_token: "abc123".to_string(),
            name: "My Company".to_string(),
            slug: "a".repeat(51),
        };
        assert!(long_slug.validate().is_err());
    }

    fn refusal(raw: &str) -> String {
        match normalize_signup_slug(raw) {
            Err(AppError::Validation(message)) => message,
            other => panic!("{raw:?} should be refused with a validation error, got {other:?}"),
        }
    }

    /// FESF-17 (backend half): a website signup could take `admin`, `api` or
    /// `dashboard` because `complete_signup` never looked at `RESERVED_SLUGS`.
    #[test]
    fn test_signup_slug_refuses_every_reserved_name() {
        for reserved in crate::models::RESERVED_SLUGS {
            assert!(
                refusal(reserved).contains("reserved"),
                "{reserved} is reserved for POST /organizations and must be refused at signup"
            );
        }
        for name in ["admin", "api", "dashboard"] {
            assert!(crate::models::RESERVED_SLUGS.contains(&name));
        }
    }

    #[test]
    fn test_signup_slug_is_normalised_before_the_reserved_check() {
        // `complete_signup` lower-cases and trims what the visitor typed: the check has to see
        // that form, or `Admin` and ` api ` would still get through.
        for typed in ["Admin", "ADMIN", " admin ", "  Dashboard\t", "\nApi"] {
            assert!(refusal(typed).contains("reserved"), "{typed:?}");
        }
    }

    #[test]
    fn test_signup_slug_accepts_what_it_accepted_before() {
        // Only reserved names are new. Names that merely contain one, a leading digit and a
        // double hyphen (the website suggests `3m-labs-x7k2q9`; check-slug calls both valid) keep
        // working.
        for (typed, stored) in [
            ("my-company", "my-company"),
            ("My-Company", "my-company"),
            (" acme ", "acme"),
            ("admin-1a2b3c", "admin-1a2b3c"),
            ("api2", "api2"),
            ("my-api", "my-api"),
            ("3m-labs-x7k2q9", "3m-labs-x7k2q9"),
            ("123", "123"),
            ("acme--co", "acme--co"),
        ] {
            assert_eq!(normalize_signup_slug(typed).unwrap(), stored, "{typed:?}");
        }
    }

    #[test]
    fn test_signup_slug_keeps_the_format_rules_and_their_messages() {
        assert!(refusal("my_company").contains("lowercase letters, digits, and hyphens"));
        assert!(refusal("my company").contains("lowercase letters, digits, and hyphens"));
        assert!(refusal("-acme").contains("start or end with a hyphen"));
        assert!(refusal("acme-").contains("start or end with a hyphen"));
    }

    #[test]
    fn test_signup_slug_length_is_checked_after_the_trim() {
        // Three spaces passed the 3-50 request check and used to be stored as an empty slug.
        for padded in ["   ", "  a  ", " ab ", "	ab	"] {
            assert!(
                refusal(padded).contains("Slug must be 3-50 characters"),
                "{padded:?}"
            );
        }
        let long = format!(" {} ", "a".repeat(51));
        assert!(refusal(&long).contains("Slug must be 3-50 characters"));
        assert_eq!(normalize_signup_slug(" abc ").unwrap(), "abc");
        assert_eq!(
            normalize_signup_slug(&"a".repeat(50)).unwrap(),
            "a".repeat(50)
        );
    }

    /// The reserved name has to be refused BEFORE the one-time signup token is
    /// consumed: a refused slug must leave the token usable for a retry.
    #[test]
    fn test_complete_signup_checks_the_slug_before_it_consumes_the_token() {
        let source = include_str!("email_login.rs");
        let from_start = &source[source
            .find("pub async fn complete_signup(")
            .expect("complete_signup")..];
        // Search the handler only: it ends at the first `}` in column 0. The literals this
        // test searches for are also written further down the file (in this test itself), and
        // they must not be able to satisfy it when the handler loses a statement.
        let body = &from_start[..from_start
            .find("\n}\n")
            .expect("the end of complete_signup")];
        assert!(
            body.contains("Signup completed"),
            "the searched slice must reach the end of complete_signup"
        );
        assert!(
            !body.contains("#[cfg(test)]"),
            "the searched slice must not reach the tests"
        );
        let checked = body
            .find("normalize_signup_slug(&request.slug)?")
            .expect("complete_signup validates the slug with normalize_signup_slug");
        let consumed = body
            .find("UPDATE email_login_codes SET used_at = NOW() WHERE id = $1 AND used_at IS NULL")
            .expect("complete_signup consumes the token");
        assert!(
            checked < consumed,
            "the slug check must come before the token is consumed"
        );
        // The token is burned in the same transaction as the organization and
        // its key, after both inserts, so a failed insert leaves it unused.
        let created = body
            .find("INSERT INTO organizations")
            .expect("complete_signup creates the organization");
        let committed = body
            .find("tx.commit().await?")
            .expect("complete_signup commits one transaction");
        assert!(checked < created && created < consumed && consumed < committed);
    }

    #[test]
    fn test_complete_signup_response_serialization() {
        let response = CompleteSignupResponse {
            organization: SignupOrganization {
                id: "org-123".to_string(),
                name: "Test Org".to_string(),
                slug: "test-org".to_string(),
                billing_email: "test@example.com".to_string(),
            },
            api_key: "sp_test_abc123".to_string(),
            access_token: "jwt-access-token".to_string(),
            refresh_token: "jwt-refresh-token".to_string(),
            token_type: "Bearer".to_string(),
            expires_in: 86400,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("org-123"));
        assert!(json.contains("test-org"));
        assert!(json.contains("sp_test_abc123"));
        assert!(json.contains("jwt-access-token"));
        assert!(json.contains("Bearer"));
    }

    #[test]
    fn test_signup_organization_serialization() {
        let org = SignupOrganization {
            id: "org-456".to_string(),
            name: "New Organization".to_string(),
            slug: "new-org".to_string(),
            billing_email: "billing@neworg.com".to_string(),
        };

        let json = serde_json::to_string(&org).unwrap();
        assert!(json.contains("org-456"));
        assert!(json.contains("New Organization"));
        assert!(json.contains("new-org"));
        assert!(json.contains("billing@neworg.com"));
    }

    // BEAUTH-06: a throttled verify says how long to wait.
    #[test]
    fn wait_text_names_the_remaining_window() {
        assert_eq!(wait_text(0), "1 second");
        assert_eq!(wait_text(45), "45 seconds");
        assert_eq!(wait_text(60), "1 minute");
        assert_eq!(wait_text(61), "2 minutes");
        assert_eq!(wait_text(600), "10 minutes");
    }

    fn admin_headers(key: &str) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("X-Admin-Key", key.parse().unwrap());
        headers
    }

    #[test]
    fn email_signup_open_mode_does_not_need_admin_key() {
        assert!(authorize_email_signup(
            true,
            &RegistrationMode::Open,
            Some("secret"),
            &axum::http::HeaderMap::new(),
        )
        .is_ok());
    }

    #[test]
    fn email_signup_disabled_is_blocked_even_in_open_mode() {
        let err = authorize_email_signup(
            false,
            &RegistrationMode::Open,
            Some("secret"),
            &admin_headers("secret"),
        )
        .unwrap_err();
        assert!(matches!(err, AppError::Authorization(_)));
    }

    #[test]
    fn email_signup_closed_mode_accepts_matching_admin_key() {
        assert!(authorize_email_signup(
            true,
            &RegistrationMode::Closed,
            Some("secret"),
            &admin_headers("secret"),
        )
        .is_ok());
    }

    #[test]
    fn email_signup_closed_mode_rejects_missing_or_wrong_admin_key() {
        let no_header = authorize_email_signup(
            true,
            &RegistrationMode::Closed,
            Some("secret"),
            &axum::http::HeaderMap::new(),
        )
        .unwrap_err();
        assert!(matches!(no_header, AppError::Authorization(_)));

        let wrong = authorize_email_signup(
            true,
            &RegistrationMode::Closed,
            Some("secret"),
            &admin_headers("nope"),
        )
        .unwrap_err();
        assert!(matches!(wrong, AppError::Authorization(_)));
    }

    #[test]
    fn email_signup_closed_mode_rejects_when_no_admin_key_is_configured() {
        let err = authorize_email_signup(
            true,
            &RegistrationMode::Closed,
            None,
            &admin_headers("anything"),
        )
        .unwrap_err();
        assert!(matches!(err, AppError::Authorization(_)));
    }

    #[test]
    fn email_signup_invite_mode_is_not_implemented() {
        let err = authorize_email_signup(
            true,
            &RegistrationMode::Invite,
            Some("secret"),
            &admin_headers("secret"),
        )
        .unwrap_err();
        assert!(matches!(err, AppError::Authorization(_)));
    }
}
