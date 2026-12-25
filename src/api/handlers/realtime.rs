//! Real-time API Handlers (WebSocket and SSE)
//!
//! This module provides real-time communication channels for:
//! - Job status updates
//! - Queue activity
//! - Worker heartbeats
//! - System events

use axum::{
    extract::{
        ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Extension, Path, Query, RawQuery, State,
    },
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{sse::Event, IntoResponse, Sse},
};
use futures::{
    stream::{SplitSink, SplitStream, Stream},
    SinkExt, StreamExt,
};
use jsonwebtoken::{decode, DecodingKey, Validation};
use redis::AsyncCommands;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

pub use crate::announce::RealtimeEvent;

use crate::announce::events_channel;
use crate::api::handlers::auth::{is_token_revoked, Claims};
use crate::api::handlers::org_events::OrgEvents;
use crate::api::handlers::require_queue_access;
use crate::api::AppState;
use crate::cache::RedisCache;
use crate::error::{AppError, AppResult};
use crate::models::{queue_scope_allows, validate_no_nul, ApiKeyContext, NUL_REFUSED};
use crate::shutdown::Hold;

/// Maximum SSE connection duration (30 minutes)
const MAX_SSE_DURATION_SECS: u64 = 1800;

/// Maximum WebSocket connection duration (1 hour). The key and the session are
/// re-checked while the socket is open, but a socket must not live forever on a
/// single upgrade; clients reconnect after the normal close (1000).
const MAX_WEBSOCKET_DURATION_SECS: u64 = 3600;

/// SSE poll interval for jobs (2 seconds)
const SSE_JOB_POLL_INTERVAL_SECS: u64 = 2;

/// SSE poll interval for queues (5 seconds)
const SSE_QUEUE_POLL_INTERVAL_SECS: u64 = 5;

/// WebSocket ping interval
/// Made configurable via constant
const WEBSOCKET_PING_INTERVAL_SECS: u64 = 30;

/// Largest message a client may send over the WebSocket. A subscribe command
/// is a few names; the default of 64 MiB let one message occupy the runtime.
const MAX_CLIENT_MESSAGE_BYTES: usize = 64 * 1024;

/// Subscriptions one connection may hold.
const MAX_FILTERS_PER_SOCKET: usize = 1000;

/// How long a client may take to read one message. Without a limit one that
/// stopped reading kept its socket past its token, its key and its maximum age.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a client may take to answer the close frame.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Events of `events=` that the organization's channel carries, on `/ws` and on
/// `/events`.
const CHANNEL_EVENTS: &[&str] = &[
    "job.created",
    "job.status",
    "job.completed",
    "job.failed",
    "worker.registered",
    "worker.heartbeat",
    "worker.deregistered",
];

/// `/events` makes these itself.
const SYSTEM_HEALTH: &str = "system.health";

/// Names the 1.7 SDKs offer that never arrive on these two streams. Next to a
/// name that does, they are taken without a word: a program that lists them
/// works today.
const NEVER_SENT: &[&str] = &[
    "ping",
    "error",
    "heartbeat",
    "queue.stats",
    "queue.paused",
    "queue.resumed",
    "job.started",
    "job.progress",
    "job.retrying",
    "schedule.triggered",
    "worker.joined",
    "worker.left",
    "worker.active",
    "worker.inactive",
];

/// The names of `events=`; `None` is every event. `with_health`: the stream
/// sends `system.health` too.
///
/// A name nobody knows, and a list that no event can match, are refused: the
/// stream opened, stayed open and stayed silent.
fn event_names(raw: Option<&str>, with_health: bool) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut wanted = Vec::new();
    for name in raw.split(',').map(|name| name.trim().to_lowercase()) {
        match name.as_str() {
            "" => {}
            "*" => return Ok(None),
            // What the SDKs call it.
            "job.status_changed" => wanted.push("job.status".to_string()),
            known if CHANNEL_EVENTS.contains(&known) => wanted.push(name),
            SYSTEM_HEALTH if with_health => wanted.push(name),
            known if NEVER_SENT.contains(&known) || known == SYSTEM_HEALTH => {}
            _ => {
                return Err(format!(
                    "Unknown event '{}'. {}",
                    name.chars().take(100).collect::<String>(),
                    events_sent(with_health)
                ))
            }
        }
    }
    if wanted.is_empty() {
        return Err(format!(
            "'events' names no event of this stream. {}",
            events_sent(with_health)
        ));
    }
    Ok(Some(wanted))
}

fn events_sent(with_health: bool) -> String {
    let health = if with_health { ", system.health" } else { "" };
    format!("It sends {}{health}", CHANNEL_EVENTS.join(", "))
}

/// A queue name of a filter; `*` is every queue.
fn validate_queue_filter(queue: &str) -> Result<(), &'static str> {
    if queue == "*" {
        return Ok(());
    }
    if queue.is_empty() {
        return Err("Queue filter is empty");
    }
    // Characters, like queue names everywhere else: a 100-character name
    // of multi-byte letters is a valid queue.
    if queue.chars().count() > 100 {
        return Err("Queue filter too long");
    }
    if !queue
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err("Queue filter contains invalid characters");
    }
    Ok(())
}

/// Maximum WebSocket connections per organization
const MAX_WEBSOCKET_CONNECTIONS_PER_ORG: usize = 100;

/// Maximum concurrent global SSE streams (`/events`) per organization. Each one
/// holds a Redis pub/sub connection, so it is capped like WebSocket connections.
const MAX_SSE_CONNECTIONS_PER_ORG: usize = 100;

/// Maximum concurrent `/events/jobs/{id}` streams per organization. Each one
/// polls the database every [`SSE_JOB_POLL_INTERVAL_SECS`].
const MAX_SSE_JOB_STREAMS_PER_ORG: usize = 100;

/// Maximum concurrent `/events/queues/{name}` streams per organization.
const MAX_SSE_QUEUE_STREAMS_PER_ORG: usize = 100;

type CurrentJobAuthRow = (String, String, Vec<String>);

/// Reload current realtime authorization, including organization lifecycle state.
/// Missing rows represent revoked/expired keys or soft-deleted organizations.
pub async fn load_current_realtime_scope(
    pool: &sqlx::PgPool,
    api_key_id: &str,
    organization_id: &str,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    sqlx::query_scalar(
        r#"
        SELECT k.queues
        FROM api_keys k
        INNER JOIN organizations o ON o.id = k.organization_id
        WHERE k.id = $1
          AND k.organization_id = $2
          AND k.is_active = TRUE
          AND (k.expires_at IS NULL OR k.expires_at > NOW())
          AND o.plan_tier <> 'deleted'
        "#,
    )
    .bind(api_key_id)
    .bind(organization_id)
    .fetch_optional(pool)
    .await
}

// ---------------------------------------------------------------------------
// Per-org connection caps
// ---------------------------------------------------------------------------

/// How often an open stream refreshes its heartbeat in the org's connection set.
const CONNECTION_HEARTBEAT_SECS: u64 = 30;

/// A connection whose heartbeat is older than this no longer counts toward the
/// cap: its process was killed (deploy SIGKILL, OOM, crash) before it could
/// remove itself. Three heartbeat intervals.
const CONNECTION_STALE_SECS: i64 = 90;

/// TTL of an org's connection set, refreshed on every admission and heartbeat,
/// so a set whose connections all died ungracefully disappears on its own.
const CONNECTION_SET_TTL_SECS: i64 = 2 * CONNECTION_STALE_SECS;

/// Upper bound for one connection-set call. On timeout or a Redis error the cap
/// fails open, as the counter it replaced did.
const CONNECTION_SET_TIMEOUT: Duration = Duration::from_millis(500);

/// The realtime stream kinds, each capped per organization on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeStream {
    /// `GET /ws`
    WebSocket,
    /// `GET /events`
    Events,
    /// `GET /events/jobs/{id}`
    Job,
    /// `GET /events/queues/{name}`
    Queue,
}

impl RealtimeStream {
    fn label(self) -> &'static str {
        match self {
            Self::WebSocket => "ws",
            Self::Events => "events",
            Self::Job => "job",
            Self::Queue => "queue",
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::WebSocket => MAX_WEBSOCKET_CONNECTIONS_PER_ORG,
            Self::Events => MAX_SSE_CONNECTIONS_PER_ORG,
            Self::Job => MAX_SSE_JOB_STREAMS_PER_ORG,
            Self::Queue => MAX_SSE_QUEUE_STREAMS_PER_ORG,
        }
    }
}

/// Redis sorted set of an org's open connections of one kind: one member per
/// connection, scored with its last heartbeat (unix seconds). The cap counts
/// members with a recent heartbeat only.
///
/// Before 0.1.121 this was a plain counter (`ws_connections:{org}` /
/// `sse_connections:{org}`) decremented on close. A replica killed before its
/// streams closed never decremented, and because every new connection refreshed
/// the counter's TTL, the phantom count of an active org never decayed: after
/// enough deploys the org was refused every realtime connection (BEAUTH-14).
pub fn realtime_connections_key(stream: RealtimeStream, org_id: &str) -> String {
    format!("realtime_connections:{}:{}", stream.label(), org_id)
}

/// Prune members whose heartbeat stopped, then admit the connection if the
/// org is under the cap. Returns `{admitted, live members}`.
static ADMIT_CONNECTION: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', ARGV[2])
        local live = redis.call('ZCARD', KEYS[1])
        if live >= tonumber(ARGV[3]) then
            return {0, live}
        end
        redis.call('ZADD', KEYS[1], ARGV[1], ARGV[4])
        redis.call('EXPIRE', KEYS[1], ARGV[5])
        return {1, live + 1}
        "#,
    )
});

/// One admitted realtime connection: its member in the org's connection set.
///
/// Dropping the slot removes the member. A process that dies before that leaves
/// a member whose heartbeat stops, which stops counting after
/// [`CONNECTION_STALE_SECS`].
struct ConnectionSlot {
    /// `None` without Redis (nothing to count) or once released.
    cache: Option<RedisCache>,
    key: String,
    id: String,
    /// Refreshes the member. In a task of its own: a stream whose client has
    /// stopped reading is not polled, dropped out of the set after a while and
    /// made room for another one.
    heartbeat: Option<tokio::task::AbortHandle>,
    /// The end of the process waits for the member to be removed.
    hold: Option<Hold>,
}

impl ConnectionSlot {
    /// Admit a connection of `stream` for `org_id`, or return the number of live
    /// connections when the org is at its cap.
    async fn admit(state: &AppState, stream: RealtimeStream, org_id: &str) -> Result<Self, usize> {
        let mut slot = Self {
            cache: state.cache.clone(),
            key: realtime_connections_key(stream, org_id),
            id: uuid::Uuid::new_v4().to_string(),
            heartbeat: None,
            hold: Some(state.shutdown.hold()),
        };
        let Some(cache) = slot.cache.clone() else {
            return Ok(slot);
        };
        let now = chrono::Utc::now().timestamp();
        let admit = async {
            let mut conn = cache.get_connection().await?;
            let reply: (i64, i64) = ADMIT_CONNECTION
                .key(&slot.key)
                .arg(now)
                .arg(now - CONNECTION_STALE_SECS)
                .arg(stream.limit())
                .arg(&slot.id)
                .arg(CONNECTION_SET_TTL_SECS)
                .invoke_async(&mut conn)
                .await?;
            Ok::<_, anyhow::Error>(reply)
        };
        match tokio::time::timeout(CONNECTION_SET_TIMEOUT, admit).await {
            Ok(Ok((1, _))) => {}
            Ok(Ok((_, live))) => {
                warn!(
                    org_id = %org_id,
                    stream = stream.label(),
                    live,
                    limit = stream.limit(),
                    "Realtime connection limit exceeded"
                );
                slot.cache = None;
                return Err(live.max(0) as usize);
            }
            Ok(Err(e)) => {
                warn!(error = %e, org_id = %org_id, "Realtime connection cap unavailable; admitting");
            }
            Err(_) => {
                warn!(org_id = %org_id, "Realtime connection cap timed out; admitting");
            }
        }
        let beats = keep_alive(cache, slot.key.clone(), slot.id.clone());
        slot.heartbeat = Some(tokio::spawn(beats).abort_handle());
        Ok(slot)
    }
}

/// Refresh a connection's heartbeat for ever (re-adding it if it was pruned).
async fn keep_alive(cache: RedisCache, key: String, id: String) {
    loop {
        tokio::time::sleep(Duration::from_secs(CONNECTION_HEARTBEAT_SECS)).await;
        let now = chrono::Utc::now().timestamp();
        let beat = async {
            let mut conn = cache.get_connection().await?;
            redis::pipe()
                .zadd(&key, &id, now)
                .ignore()
                .expire(&key, CONNECTION_SET_TTL_SECS)
                .ignore()
                .query_async::<()>(&mut conn)
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        if !matches!(
            tokio::time::timeout(CONNECTION_SET_TIMEOUT, beat).await,
            Ok(Ok(()))
        ) {
            debug!(key = %key, "Realtime connection heartbeat failed");
        }
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        let hold = self.hold.take();
        let Some(cache) = self.cache.take() else {
            return;
        };
        let key = std::mem::take(&mut self.key);
        let id = std::mem::take(&mut self.id);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let remove = async {
                    let mut conn = cache.get_connection().await?;
                    let _: i64 = conn.zrem(&key, &id).await?;
                    Ok::<_, anyhow::Error>(())
                };
                if !matches!(
                    tokio::time::timeout(CONNECTION_SET_TIMEOUT, remove).await,
                    Ok(Ok(()))
                ) {
                    // Not fatal: the member stops counting once its heartbeat is stale.
                    warn!(key = %key, "Failed to release realtime connection slot");
                }
                drop(hold);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Stream authorization
// ---------------------------------------------------------------------------

/// How long a stream trusts its last authorization check before re-reading the
/// key from the database and the session from Redis. Bounds revocation latency
/// without one query per forwarded event.
const SSE_AUTH_RECHECK_SECS: u64 = 2;

/// Expiry and revocation handles of the access JWT a realtime stream was opened
/// with. Empty for an API-key stream: the key itself is re-read from the
/// database, and it has no session.
#[derive(Debug, Clone, Default)]
struct StreamSession {
    jti: Option<String>,
    sid: Option<String>,
    /// Unix second after which the auth middleware no longer accepts the token
    /// (`exp` plus the validation leeway). Closing earlier would only make the
    /// client reconnect with a token that still works.
    valid_until: Option<i64>,
}

/// Read the session of the credential `authenticate_api_key_allow_query`
/// accepted for this request: the `Authorization: Bearer` value when present,
/// otherwise the first non-empty `token` / `api_key` query value, the order the
/// middleware uses. Only a JWT has a session.
///
/// The token is decoded again only to learn `exp` / `jti` / `sid`, which the
/// middleware does not pass on: the org and the queue scope still come from
/// `ctx`, and a token that does not belong to `ctx` is refused.
fn stream_session(
    state: &AppState,
    headers: &HeaderMap,
    raw_query: Option<&str>,
    ctx: &ApiKeyContext,
) -> Result<StreamSession, &'static str> {
    let from_header = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .map(str::to_string);
    let token = from_header.or_else(|| {
        url::form_urlencoded::parse(raw_query.unwrap_or("").as_bytes())
            .find(|(key, value)| (key == "token" || key == "api_key") && !value.is_empty())
            .map(|(_, value)| value.into_owned())
    });
    let Some(token) = token.filter(|t| t.starts_with("eyJ")) else {
        return Ok(StreamSession::default());
    };
    let validation = Validation::default();
    let claims = DecodingKey::from_secret(state.settings.jwt.secret.as_bytes())
        .and_then(|key| decode::<Claims>(&token, &key, &validation))
        .map(|data| data.claims)
        .ok()
        .filter(|claims| {
            claims.token_type == "access"
                && claims.api_key_id == ctx.api_key_id
                && claims.org_id == ctx.organization_id
        })
        .ok_or("Invalid token")?;
    Ok(StreamSession {
        valid_until: Some(claims.exp.saturating_add(validation.leeway as i64)),
        jti: Some(claims.jti),
        sid: claims.sid,
    })
}

/// Why a realtime stream ended on the server's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    /// The access token the stream was opened with expired.
    TokenExpired,
    /// Logout, token or session revocation, a revoked or expired key, or a
    /// deleted organization.
    Revoked,
    /// The connection reached its maximum age.
    MaxAge,
    /// The authorization lookup failed; the stream fails closed.
    AuthUnavailable,
    /// The Redis pub/sub channel could not be opened or closed.
    ChannelClosed,
    /// The server is stopping.
    Shutdown,
}

impl StreamEnd {
    /// The `Error` event a WebSocket client receives before the close frame.
    fn message(self) -> Option<&'static str> {
        match self {
            Self::TokenExpired => Some("Access token expired"),
            Self::Revoked => Some("Authorization revoked"),
            Self::MaxAge | Self::Shutdown => None,
            Self::AuthUnavailable => Some("Authorization check failed"),
            Self::ChannelClosed => {
                Some("Realtime event channel closed; reconnect to resume events")
            }
        }
    }

    /// The WebSocket close frame. 1008 tells the dashboard not to reconnect with
    /// the same token; every other code makes clients reconnect.
    fn close_frame(self) -> CloseFrame {
        let (code, reason) = match self {
            Self::TokenExpired => (close_code::POLICY, "token expired"),
            Self::Revoked => (close_code::POLICY, "authorization revoked"),
            Self::MaxAge => (close_code::NORMAL, "maximum connection age reached"),
            Self::AuthUnavailable => (close_code::ERROR, "authorization check failed"),
            Self::ChannelClosed => (close_code::ERROR, "event channel closed"),
            Self::Shutdown => (close_code::AWAY, "server is restarting"),
        };
        CloseFrame {
            code,
            reason: reason.into(),
        }
    }
}

/// Keeps a long-lived stream's authorization current. The stream ends at its
/// deadline (token expiry or maximum age, whichever is first) and when a
/// re-check finds the session revoked (logout) or the key revoked, expired or
/// in a deleted org. The re-check also picks up a narrowed queue scope.
struct StreamAuth {
    api_key_id: String,
    org_id: String,
    session: StreamSession,
    deadline: Instant,
    deadline_reason: StreamEnd,
    /// The key's queue scope as of `checked_at`.
    scope: Vec<String>,
    checked_at: Option<Instant>,
}

impl StreamAuth {
    fn new(ctx: &ApiKeyContext, session: StreamSession, max_age: Duration) -> Self {
        let now = Instant::now();
        let (mut deadline, mut deadline_reason) = (now + max_age, StreamEnd::MaxAge);
        if let Some(valid_until) = session.valid_until {
            let left = valid_until.saturating_sub(chrono::Utc::now().timestamp());
            let token_deadline = now + Duration::from_secs(left.max(0) as u64);
            if token_deadline <= deadline {
                (deadline, deadline_reason) = (token_deadline, StreamEnd::TokenExpired);
            }
        }
        Self {
            api_key_id: ctx.api_key_id.clone(),
            org_id: ctx.organization_id.clone(),
            session,
            deadline,
            deadline_reason,
            scope: ctx.queues.clone(),
            checked_at: None,
        }
    }

    fn scope(&self) -> &[String] {
        &self.scope
    }

    fn allows_queue(&self, queue: &str) -> bool {
        queue_scope_allows(&self.scope, queue)
    }

    /// The deadline and the session. Redis is a cache of `revoked_sessions`;
    /// a missing Redis key still has to be checked in Postgres.
    async fn check_session(&self, state: &AppState) -> Result<(), StreamEnd> {
        if Instant::now() >= self.deadline {
            return Err(self.deadline_reason);
        }
        if self.session.jti.is_some() || self.session.sid.is_some() {
            let jti = self.session.jti.as_deref().unwrap_or("");
            // A database error is not a revocation: keep the stream and check
            // again on the next turn.
            match is_token_revoked(
                state.cache.as_ref(),
                state.db.pool(),
                jti,
                self.session.sid.as_deref(),
            )
            .await
            {
                Ok(true) => return Err(StreamEnd::Revoked),
                Ok(false) => {}
                Err(e) => warn!(error = %e, "Stream session revocation check failed"),
            }
        }
        Ok(())
    }

    /// Re-authorize now: the session, then the key and its current scope.
    async fn recheck(&mut self, state: &AppState) -> Result<(), StreamEnd> {
        self.check_session(state).await?;
        match load_current_realtime_scope(state.db.pool(), &self.api_key_id, &self.org_id).await {
            Ok(Some(scope)) => {
                self.scope = scope;
                self.checked_at = Some(Instant::now());
                Ok(())
            }
            Ok(None) => Err(StreamEnd::Revoked),
            Err(e) => {
                error!(error = %e, org_id = %self.org_id, "Realtime authorization lookup failed");
                Err(StreamEnd::AuthUnavailable)
            }
        }
    }

    /// [`Self::recheck`] when the last one is older than [`SSE_AUTH_RECHECK_SECS`].
    async fn recheck_if_due(&mut self, state: &AppState) -> Result<(), StreamEnd> {
        let fresh = self
            .checked_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(SSE_AUTH_RECHECK_SECS));
        if fresh {
            if Instant::now() >= self.deadline {
                return Err(self.deadline_reason);
            }
            return Ok(());
        }
        self.recheck(state).await
    }
}

/// One subscription: the events of a queue, of a job, or of a job if it is in
/// that queue. Without either it is every event.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SubscriptionFilter {
    queue: Option<String>,
    job_id: Option<String>,
}

/// What a connection asked for. An event is sent when any subscription matches
/// it. Kept by name, so that an event costs the same against one subscription
/// and against a thousand.
#[derive(Debug, Default)]
struct Subscriptions {
    /// `*`
    everything: bool,
    queues: HashSet<String>,
    jobs: HashSet<String>,
    /// Queues by job id.
    jobs_in_queues: HashMap<String, HashSet<String>>,
    /// A connection starts with every event. Its first subscription ends that,
    /// also when it is removed again: a page that leaves its last queue must
    /// not get the events of all of them.
    narrowed: bool,
    /// A subscribe that named nothing asked for every event. It counts while
    /// there is no other subscription, as it always has: the SDKs send it for
    /// filters the server does not know.
    unnamed: bool,
}

impl Subscriptions {
    /// The ones of the URL.
    fn from_query(query: &SubscribeQuery) -> Self {
        let mut subscriptions = Self::default();
        let mut queues: Vec<Option<String>> = query.queue_names().map(Some).collect();
        if queues.is_empty() && query.job_id.is_some() {
            queues.push(None);
        }
        for queue in queues {
            subscriptions.insert(SubscriptionFilter {
                queue,
                job_id: query.job_id.clone(),
            });
        }
        subscriptions
    }

    fn len(&self) -> usize {
        usize::from(self.everything)
            + self.queues.len()
            + self.jobs.len()
            + self
                .jobs_in_queues
                .values()
                .map(HashSet::len)
                .sum::<usize>()
    }

    fn contains(&self, filter: &SubscriptionFilter) -> bool {
        match (named(&filter.queue), &filter.job_id) {
            (None, None) => self.everything,
            (Some(queue), None) => self.queues.contains(queue),
            (None, Some(job)) => self.jobs.contains(job),
            (Some(queue), Some(job)) => self
                .jobs_in_queues
                .get(job)
                .is_some_and(|queues| queues.contains(queue)),
        }
    }

    fn insert(&mut self, filter: SubscriptionFilter) {
        self.narrowed = true;
        let queue = filter.queue.filter(|queue| queue != "*");
        match (queue, filter.job_id) {
            (None, None) => self.everything = true,
            (Some(queue), None) => {
                self.queues.insert(queue);
            }
            (None, Some(job)) => {
                self.jobs.insert(job);
            }
            (Some(queue), Some(job)) => {
                self.jobs_in_queues.entry(job).or_default().insert(queue);
            }
        }
    }

    /// Adds the ones that are not there yet. Over the limit nothing is added,
    /// so a client never ends up with an unknown part of what it asked for.
    fn install(
        &mut self,
        wanted: impl Iterator<Item = SubscriptionFilter>,
    ) -> Result<(), &'static str> {
        let new: HashSet<SubscriptionFilter> =
            wanted.filter(|filter| !self.contains(filter)).collect();
        if self.len() + new.len() > MAX_FILTERS_PER_SOCKET {
            return Err(TOO_MANY_SUBSCRIPTIONS);
        }
        for filter in new {
            self.insert(filter);
        }
        Ok(())
    }

    /// Remove every subscription whose fields equal the ones named here. A field
    /// that is not named fits any value, so a queue takes the jobs in it along,
    /// and a job id leaves the subscription to a whole queue in place.
    fn remove(&mut self, queues: &[String], job_id: Option<&str>) {
        for queue in queues {
            match (queue.as_str(), job_id) {
                ("*", None) => self.everything = false,
                ("*", Some(job)) => {
                    self.jobs.remove(job);
                }
                (queue, None) => {
                    self.queues.remove(queue);
                    self.jobs_in_queues.retain(|_, queues| {
                        queues.remove(queue);
                        !queues.is_empty()
                    });
                }
                (queue, Some(job)) => {
                    if let Some(queues) = self.jobs_in_queues.get_mut(job) {
                        queues.remove(queue);
                        if queues.is_empty() {
                            self.jobs_in_queues.remove(job);
                        }
                    }
                }
            }
        }
        if let (true, Some(job)) = (queues.is_empty(), job_id) {
            self.jobs.remove(job);
            self.jobs_in_queues.remove(job);
        }
    }

    fn matches(&self, event: &RealtimeEvent) -> bool {
        if self.len() == 0 {
            return self.unnamed || !self.narrowed;
        }
        self.everything
            || event
                .queue_name()
                .is_some_and(|queue| self.queues.contains(queue))
            || event.job_id().is_some_and(|job| {
                self.jobs.contains(job)
                    || self.jobs_in_queues.get(job).is_some_and(|queues| {
                        event.queue_name().is_some_and(|q| queues.contains(q))
                    })
            })
    }
}

/// `*` names no queue.
fn named(queue: &Option<String>) -> Option<&str> {
    queue.as_deref().filter(|queue| *queue != "*")
}

/// Whether the key may see the event. One that belongs to no queue is about the
/// server.
fn in_key_scope(event: &RealtimeEvent, key_queues: &[String]) -> bool {
    event
        .queue_name()
        .is_none_or(|queue| queue_scope_allows(key_queues, queue))
}

#[derive(Debug, Default, Deserialize)]
pub struct SubscribeQuery {
    /// One queue; `*` is every queue.
    pub queue: Option<String>,
    /// Several, separated by commas.
    pub queues: Option<String>,
    pub job_id: Option<String>,
    /// Only events of this worker, which are the `worker.*` ones.
    pub worker_id: Option<String>,
    /// Event names, separated by commas.
    pub events: Option<String>,
    /// An access JWT, for clients that cannot send a header.
    pub token: Option<String>,
}

impl SubscribeQuery {
    fn queue_names(&self) -> impl Iterator<Item = String> + '_ {
        let several = self.queues.iter().flat_map(|names| names.split(','));
        self.queue
            .iter()
            .map(String::as_str)
            .chain(several)
            .map(|name| name.trim().to_string())
    }

    /// Refuse what the key may not see, and filters that nothing can match.
    fn check(&self, ctx: &ApiKeyContext) -> Result<(), Refused> {
        let bad = |message: &str| Err((StatusCode::BAD_REQUEST, message.to_string()));
        for queue in self.queue_names() {
            if let Err(message) = validate_queue_filter(&queue) {
                return bad(message);
            }
            if queue != "*" && !ctx.can_access_queue(&queue) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Queue is outside API key scope".to_string(),
                ));
            }
        }
        if self.queue_names().count() > MAX_FILTERS_PER_SOCKET {
            return bad(TOO_MANY_SUBSCRIPTIONS);
        }
        if self.job_id.as_deref() == Some("") {
            return bad("Job filter is empty");
        }
        if let Some(Err(_)) = self.job_id.as_deref().map(validate_no_nul) {
            return bad(NUL_REFUSED);
        }
        if self.worker_id.as_deref() == Some("") {
            return bad("Worker filter is empty");
        }
        Ok(())
    }

    fn worker_matches(&self, event: &RealtimeEvent) -> bool {
        self.worker_id.is_none() || self.worker_id.as_deref() == event.worker_id()
    }
}

/// A realtime request that does not become a stream.
type Refused = (StatusCode, String);

/// WebSocket upgrade handler
///
/// Now requires authentication token in query parameter.
/// WebSocket cannot use headers for auth, so token must be in query string.
pub async fn websocket_handler(
    ws: WebSocketUpgrade,
    Extension(ctx): Extension<ApiKeyContext>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<SubscribeQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, Refused> {
    // Scope the stream to the organization the `authenticate_api_key` middleware already
    // authenticated (Bearer API key, or an ACCESS JWT / api_key supplied via query). Do
    // NOT re-decode `?token=` here: the previous in-handler decode used
    // `Validation::default()` with no token-type check, so it accepted REFRESH tokens
    // (which must never grant data access), and it scoped by the token's org instead of
    // the authenticated principal — letting a Bearer identity and a `?token` identity
    // disagree. The middleware already rejects refresh tokens, revoked/blacklisted
    // tokens, and inactive keys, so trusting its context (as the SSE handlers do) is the
    // single source of truth. (`stream_session` reads only the expiry and revocation
    // handles of that same credential.)
    let org_id = ctx.organization_id.clone();

    query.check(&ctx)?;
    let events = event_names(query.events.as_deref(), false)
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;

    let session = stream_session(&state, &headers, raw_query.as_deref(), &ctx)
        .map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;

    // Take a slot in the org's connection set before the upgrade. The slot moves
    // into the upgrade callback, so a handshake that never completes drops it and
    // releases the slot again.
    let slot = ConnectionSlot::admit(&state, RealtimeStream::WebSocket, &org_id)
        .await
        .map_err(|_| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many WebSocket connections".to_string(),
            )
        })?;

    info!(org_id = %org_id, "WebSocket connection requested");
    // The key's queue scope (re-read while the socket is open) is enforced on the
    // event fan-out: a scoped key must never receive events for other queues.
    let auth = StreamAuth::new(
        &ctx,
        session,
        Duration::from_secs(MAX_WEBSOCKET_DURATION_SECS),
    );
    let channel = listen(&state, &org_id).await;
    Ok(ws
        .max_message_size(MAX_CLIENT_MESSAGE_BYTES)
        .max_frame_size(MAX_CLIENT_MESSAGE_BYTES)
        .on_upgrade(move |socket| {
            handle_websocket(socket, query, events, auth, slot, channel, state)
        }))
}

/// Listen to the organization's events; `None` without Redis.
///
/// Called before the request is answered. A client that has its answer may
/// create a job at once, and used to miss the events of the moment in which the
/// server was still connecting to Redis.
async fn listen(state: &AppState, org_id: &str) -> Result<Option<OrgEvents>, StreamEnd> {
    let Some(cache) = &state.cache else {
        return Ok(None);
    };
    match cache.subscribe(&events_channel(org_id)).await {
        Ok(pubsub) => {
            let payloads = pubsub
                .into_on_message()
                .filter_map(|message| std::future::ready(message.get_payload::<String>().ok()));
            Ok(Some(OrgEvents::new(org_id, payloads)))
        }
        Err(e) => {
            warn!(error = %e, org_id = %org_id, "Realtime stream could not subscribe to the org's events");
            Err(StreamEnd::ChannelClosed)
        }
    }
}

type Sender = SplitSink<WebSocket, Message>;

/// `false` when the client is gone, or has not taken the message in
/// [`SEND_TIMEOUT`].
async fn send(sender: &mut Sender, message: Message) -> bool {
    matches!(
        tokio::time::timeout(SEND_TIMEOUT, sender.send(message)).await,
        Ok(Ok(()))
    )
}

async fn send_event(sender: &mut Sender, event: &RealtimeEvent) -> bool {
    match serde_json::to_string(event) {
        Ok(json) => send(sender, Message::Text(json.into())).await,
        Err(_) => false,
    }
}

async fn send_ping(sender: &mut Sender) -> bool {
    let timestamp = chrono::Utc::now();
    send_event(sender, &RealtimeEvent::Ping { timestamp }).await
}

fn error_event(message: &str) -> RealtimeEvent {
    RealtimeEvent::Error {
        message: message.to_string(),
        timestamp: chrono::Utc::now(),
    }
}

/// Send the reason a WebSocket ends (an `Error` event, then the close frame),
/// and give the client a moment to answer: closing with something still unread
/// can take the close frame away from it.
async fn close_websocket(
    sender: &mut Sender,
    receiver: &mut SplitStream<WebSocket>,
    end: StreamEnd,
) {
    if let Some(message) = end.message() {
        if !send_event(sender, &error_event(message)).await {
            return;
        }
    }
    if send(sender, Message::Close(Some(end.close_frame()))).await {
        let answered = async { while let Some(Ok(_)) = receiver.next().await {} };
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, answered).await;
    }
}

/// Handle WebSocket connection
///
/// Events come from the org's Redis pub/sub channel and are filtered by the
/// subscription and the key's current scope. Authorization is re-checked at
/// most every [`SSE_AUTH_RECHECK_SECS`] before an event is revealed and on every
/// ping, not with a database query per event (BEFLOW-14).
async fn handle_websocket(
    socket: WebSocket,
    query: SubscribeQuery,
    events: Option<Vec<String>>,
    mut auth: StreamAuth,
    slot: ConnectionSlot,
    channel: Result<Option<OrgEvents>, StreamEnd>,
    state: AppState,
) {
    let (mut sender, mut receiver) = socket.split();
    let org_id = auth.org_id.clone();
    let mut subscriptions = Subscriptions::from_query(&query);

    info!(
        org_id = %org_id,
        subscriptions = subscriptions.len(),
        events = ?events,
        "WebSocket connection established"
    );

    // A socket whose channel could not be opened, or closes later (Redis restart,
    // failover, network blip), used to keep answering pings while never delivering
    // another event; the client was never told (BEFLOW-12). Either case now sends
    // an `Error` event and closes (1011), and clients reconnect and resubscribe.
    let mut messages = match channel {
        Ok(messages) => messages,
        Err(end) => {
            close_websocket(&mut sender, &mut receiver, end).await;
            return;
        }
    };

    if !send_ping(&mut sender).await {
        return;
    }

    let ping_every = Duration::from_secs(WEBSOCKET_PING_INTERVAL_SECS);
    let mut pings = tokio::time::interval_at(Instant::now() + ping_every, ping_every);
    let deadline = auth.deadline;
    let mut shutdown = std::pin::pin!(state.shutdown.begun());

    // Main event loop. `Some(end)` = the server ends the socket.
    let end: Option<StreamEnd> = loop {
        tokio::select! {
            _ = &mut shutdown => break Some(StreamEnd::Shutdown),
            // Token expiry or maximum connection age.
            _ = tokio::time::sleep_until(deadline) => break Some(auth.deadline_reason),
            msg = receiver.next() => {
                let sent = match msg {
                    Some(Ok(Message::Text(text))) => {
                        debug!("Received text message: {}", text);
                        // Unknown text used to be ignored, so a client that sent
                        // the documented shape kept an empty filter and saw
                        // every event. Tell it, and leave the socket open.
                        let outcome = match serde_json::from_str::<ClientCommand>(&text) {
                            Ok(cmd) => apply_client_command(&mut subscriptions, cmd, &auth),
                            Err(_) => Err("Unrecognized realtime command"),
                        };
                        match outcome {
                            Ok(true) => send_ping(&mut sender).await,
                            Ok(false) => true,
                            Err(message) => {
                                send_event(&mut sender, &error_event(message)).await
                            }
                        }
                    }
                    Some(Ok(Message::Ping(data))) => send(&mut sender, Message::Pong(data)).await,
                    Some(Ok(Message::Close(_))) => {
                        info!("Client closed WebSocket connection");
                        false
                    }
                    Some(Ok(_)) => true,
                    Some(Err(e)) => {
                        warn!("WebSocket error: {}", e);
                        false
                    }
                    None => false,
                };
                if !sent {
                    break None;
                }
            }
            payload = next_pubsub_payload(&mut messages) => {
                let Some(payload) = payload else {
                    warn!(org_id = %org_id, "WebSocket org event channel closed; closing");
                    break Some(StreamEnd::ChannelClosed);
                };
                // A newer server on the same Redis may send what this one, and so
                // its clients, do not know.
                let Ok(event) = serde_json::from_str::<RealtimeEvent>(&payload) else {
                    continue;
                };
                // Re-authorize (expired token, logout, revoked/expired key, deleted
                // org, narrowed scope) before revealing anything.
                if let Err(end) = auth.recheck_if_due(&state).await {
                    break Some(end);
                }
                if in_key_scope(&event, auth.scope())
                    && subscriptions.matches(&event)
                    && query.worker_matches(&event)
                    && is_wanted(&events, &event)
                    && !send_event(&mut sender, &event).await
                {
                    break None;
                }
            }
            // Periodic pings re-check authorization too, so an idle socket also
            // ends after logout.
            _ = pings.tick() => {
                if let Err(end) = auth.recheck(&state).await {
                    break Some(end);
                }
                if !send_ping(&mut sender).await {
                    break None;
                }
            }
        }
    };

    if let Some(end) = end {
        info!(org_id = %org_id, reason = ?end, "Closing WebSocket connection");
        close_websocket(&mut sender, &mut receiver, end).await;
    }
    // The pub/sub connection and the connection slot are released on drop.
    drop(messages);
    drop(slot);
    info!(org_id = %org_id, "WebSocket connection closed");
}

/// Whether `events=` lets the event through.
fn is_wanted(events: &Option<Vec<String>>, event: &RealtimeEvent) -> bool {
    events
        .as_ref()
        .is_none_or(|names| names.iter().any(|name| name == event.event_type()))
}

/// Commands that clients can send via WebSocket.
///
/// The Node SDK sends `{"cmd":"Subscribe","queue","job_id"}`. Go, Python and
/// PHP send the same object with a lowercase `cmd`, and PHP always includes
/// null for a field it does not mean. The docs quickstart sends
/// `{"type":"subscribe","queues":["emails"]}`. Null, missing and `""` are all
/// "this field was not set".
#[derive(Debug)]
pub enum ClientCommand {
    /// Subscribe to specific queue/job updates. Each queue is its own filter
    /// (OR). `job_id` is ANDed with each of those queues.
    Subscribe {
        queues: Vec<String>,
        job_id: Option<String>,
    },
    /// Drop filters whose named fields all match. Naming nothing drops nothing.
    Unsubscribe {
        queues: Vec<String>,
        job_id: Option<String>,
    },
    /// Ping request
    Ping,
}

impl<'de> Deserialize<'de> for ClientCommand {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("realtime command must be an object"))?;
        let name = obj
            .get("cmd")
            .or_else(|| obj.get("type"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| serde::de::Error::custom("realtime command has no cmd or type"))?;
        match name.to_ascii_lowercase().as_str() {
            "ping" => Ok(ClientCommand::Ping),
            "subscribe" => Ok(ClientCommand::Subscribe {
                queues: command_queues(&value)?,
                job_id: command_job_id(&value)?,
            }),
            "unsubscribe" => Ok(ClientCommand::Unsubscribe {
                queues: command_queues(&value)?,
                job_id: command_job_id(&value)?,
            }),
            _ => Err(serde::de::Error::custom("unrecognized realtime command")),
        }
    }
}

/// `queue` plus every entry of `queues`. Null and `""` are absent.
fn command_queues<E: serde::de::Error>(value: &serde_json::Value) -> Result<Vec<String>, E> {
    let mut names = Vec::new();
    if let Some(queue) = optional_command_string(value.get("queue"))? {
        names.push(queue);
    }
    match value.get("queues") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if let Some(queue) = optional_command_string(Some(item))? {
                    names.push(queue);
                }
            }
        }
        Some(_) => return Err(E::custom("queues must be an array of strings")),
    }
    Ok(names)
}

fn command_job_id<E: serde::de::Error>(value: &serde_json::Value) -> Result<Option<String>, E> {
    optional_command_string(value.get("job_id"))
}

/// Null, missing and empty string are "not set". Anything else that is not a
/// string is a bad command.
fn optional_command_string<E: serde::de::Error>(
    value: Option<&serde_json::Value>,
) -> Result<Option<String>, E> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) if text.is_empty() => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(E::custom("expected a string")),
    }
}

const TOO_MANY_SUBSCRIPTIONS: &str = "Too many subscriptions on this connection (limit 1000)";

/// `Ok(true)` means "send a pong". The error string is an `Error` event; the
/// socket stays up. An invalid queue rejects the whole command so a bad name
/// in a list cannot subscribe the others.
fn apply_client_command(
    subscriptions: &mut Subscriptions,
    cmd: ClientCommand,
    auth: &StreamAuth,
) -> Result<bool, &'static str> {
    match cmd {
        ClientCommand::Ping => Ok(true),
        ClientCommand::Subscribe { queues, job_id } => {
            if queues.len() > MAX_FILTERS_PER_SOCKET {
                return Err(TOO_MANY_SUBSCRIPTIONS);
            }
            for queue in &queues {
                validate_queue_filter(queue)?;
            }
            if queues.is_empty() && job_id.is_none() {
                subscriptions.unnamed = true;
                return Ok(false);
            }
            // Out of scope is silent, matching the upgrade check. If every
            // named queue is out of scope the job id on this command is not
            // installed either, and the socket gets nothing for it.
            let targets: Vec<Option<String>> = if queues.is_empty() {
                vec![None]
            } else {
                queues
                    .into_iter()
                    .filter(|queue| queue == "*" || auth.allows_queue(queue))
                    .map(Some)
                    .collect()
            };
            subscriptions.install(targets.into_iter().map(|queue| SubscriptionFilter {
                queue,
                job_id: job_id.clone(),
            }))?;
            subscriptions.narrowed = true;
            Ok(false)
        }
        ClientCommand::Unsubscribe { queues, job_id } => {
            if queues.len() > MAX_FILTERS_PER_SOCKET {
                return Err("Too many queues in one command");
            }
            for queue in &queues {
                validate_queue_filter(queue)?;
            }
            // Naming nothing takes back a subscribe that named nothing, and no
            // other: PHP sends null for the field it is not unsubscribing.
            if queues.is_empty() && job_id.is_none() {
                subscriptions.narrowed |= subscriptions.unnamed;
                subscriptions.unnamed = false;
                return Ok(false);
            }
            subscriptions.remove(&queues, job_id.as_deref());
            Ok(false)
        }
    }
}

/// Terminal job statuses (stream should close when job reaches these)
const TERMINAL_STATUSES: &[&str] = &["completed", "failed", "deadletter", "cancelled"];

/// SSE stream for job updates
///
/// Closes the stream when the job reaches a terminal status. A job of another
/// organization, an unknown id and a job in a queue outside the key's scope all
/// answer the 404 `GET /jobs/{id}` gives, before the response becomes a stream.
pub async fn sse_job_handler(
    Path(job_id): Path<String>,
    Extension(ctx): Extension<ApiKeyContext>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    State(state): State<AppState>,
) -> AppResult<Sse<impl Stream<Item = Result<Event, std::io::Error>>>> {
    let org_id = ctx.organization_id.clone();
    info!(job_id = %job_id, org_id = %org_id, "SSE connection for job");

    let session = stream_session(&state, &headers, raw_query.as_deref(), &ctx)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    // Same lookup and answer as REST `GET /jobs/{id}`, before a connection slot is
    // taken and before the response upgrades to a stream: a missing id, another
    // organization's job and an out-of-scope queue are one indistinguishable 404, so
    // the stream is no oracle for job ids. A failed lookup is a 500 (fail closed).
    if visible_job_queue(&state, &ctx, &job_id).await?.is_none() {
        return Err(AppError::NotFound("Job not found".to_string()));
    }

    let slot = ConnectionSlot::admit(&state, RealtimeStream::Job, &org_id)
        .await
        .map_err(|_| AppError::RateLimit("Too many SSE connections".to_string()))?;
    let auth = StreamAuth::new(&ctx, session, Duration::from_secs(MAX_SSE_DURATION_SECS));
    let api_key_id = ctx.api_key_id.clone();

    // Poll for job status changes (filtered by org), until the job is terminal,
    // the key or session is revoked, or the deadline (token expiry or the maximum
    // stream duration) passes.
    let stream = async_stream::stream! {
        let _slot = slot;

        // Emit an SSE comment immediately so the response headers + first body
        // chunk flush right away. Without this, proxies (Cloudflare in particular)
        // buffer the response until the first poll cycle (2s), which makes the
        // connection look dead to clients with short timeouts.
        yield Ok(Event::default().comment("connected"));

        let mut last_status: Option<String> = None;
        loop {
            if state.shutdown.within(Duration::from_secs(SSE_JOB_POLL_INTERVAL_SECS)).await {
                break;
            }
            if let Err(end) = auth.check_session(&state).await {
                debug!(job_id = %job_id, reason = ?end, "SSE job stream closing");
                break;
            }

            // Query current job status with organization filter
            let result: Result<Option<CurrentJobAuthRow>, sqlx::Error> = sqlx::query_as(
                r#"
                    SELECT j.status, j.queue_name, k.queues
                    FROM jobs j
                    INNER JOIN api_keys k ON k.id = $3 AND k.organization_id = j.organization_id
                    INNER JOIN organizations o ON o.id = k.organization_id
                    WHERE j.id = $1
                      AND j.organization_id = $2
                      AND k.is_active = TRUE
                      AND (k.expires_at IS NULL OR k.expires_at > NOW())
                      AND o.plan_tier <> 'deleted'
                    "#,
            )
            .bind(&job_id)
            .bind(&org_id)
            .bind(&api_key_id)
            .fetch_optional(state.db.pool())
            .await;

            match result {
                Ok(Some((status, queue_name, queues))) => {
                    if !queue_scope_allows(&queues, &queue_name) {
                        break;
                    }
                    // Check if job reached terminal status
                    let is_terminal = TERMINAL_STATUSES.contains(&status.as_str());

                    if last_status.as_deref() != Some(&status) {
                        // Status changed, emit event
                        let event = RealtimeEvent::JobStatusChange {
                            job_id: job_id.clone(),
                            queue_name,
                            old_status: last_status.clone().unwrap_or_default(),
                            new_status: status.clone(),
                            timestamp: chrono::Utc::now(),
                        };
                        let json = serde_json::to_string(&event).unwrap_or_default();
                        yield Ok(Event::default().event("job.status").data(json));
                        last_status = Some(status);
                        if is_terminal {
                            break;
                        }
                    } else if is_terminal {
                        // Job is terminal but status didn't change - close stream
                        break;
                    } else {
                        // No change, send keepalive comment
                        yield Ok(Event::default().comment("keepalive"));
                    }
                }
                Ok(None) => {
                    // Job not found (or doesn't belong to this org) - close stream
                    let event = RealtimeEvent::Error {
                        message: "Job not found".to_string(), // Don't leak job_id
                        timestamp: chrono::Utc::now(),
                    };
                    let json = serde_json::to_string(&event).unwrap_or_default();
                    yield Ok(Event::default().event("error").data(json));
                    break;
                }
                Err(e) => {
                    error!(error = %e, job_id = %job_id, "Database error in SSE authorization poll");
                    yield Err(std::io::Error::other("SSE authorization check failed"));
                    break;
                }
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    ))
}

/// The queue of a job the key may see. An unknown id, a job of another
/// organization and one in a queue outside the key's scope are all `None`.
async fn visible_job_queue(
    state: &AppState,
    ctx: &ApiKeyContext,
    job_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let queue: Option<String> =
        sqlx::query_scalar("SELECT queue_name FROM jobs WHERE id = $1 AND organization_id = $2")
            .bind(job_id)
            .bind(&ctx.organization_id)
            .fetch_optional(state.db.pool())
            .await?;
    Ok(queue.filter(|queue| ctx.can_access_queue(queue)))
}

/// Status counts reported by the queue stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct QueueStreamCounts {
    pending: i64,
    processing: i64,
    completed: i64,
    failed: i64,
}

/// How long one queue aggregate is shared by every queue stream of the same
/// (org, queue) in this process.
const QUEUE_STATS_CACHE_SECS: u64 = 4;

/// Above this many cached (org, queue) entries, idle ones are pruned.
const QUEUE_STATS_CACHE_PRUNE_AT: usize = 1024;

type QueueStatsCell = Arc<tokio::sync::Mutex<Option<(Instant, QueueStreamCounts)>>>;

/// Per-(org, queue) cache of the queue stream's aggregate. The aggregate counts
/// every job row of the queue (completed ones included, within retention), and
/// each stream used to run it every 5 s on its own (BEFLOW-15). Concurrent
/// streams wait for one load instead of each running it.
#[derive(Default)]
struct QueueStatsCache {
    cells: Mutex<HashMap<(String, String), QueueStatsCell>>,
}

static QUEUE_STATS_CACHE: LazyLock<QueueStatsCache> = LazyLock::new(QueueStatsCache::default);

impl QueueStatsCache {
    async fn get_or_load<F, Fut, E>(
        &self,
        org_id: &str,
        queue_name: &str,
        ttl: Duration,
        load: F,
    ) -> Result<QueueStreamCounts, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<QueueStreamCounts, E>>,
    {
        let cell = {
            let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
            if cells.len() >= QUEUE_STATS_CACHE_PRUNE_AT {
                // Keep entries in use (locked) or refreshed recently.
                cells.retain(|_, cell| {
                    cell.try_lock().map_or(true, |cached| {
                        cached
                            .as_ref()
                            .is_some_and(|(at, _)| at.elapsed() < ttl * 4)
                    })
                });
            }
            cells
                .entry((org_id.to_string(), queue_name.to_string()))
                .or_default()
                .clone()
        };
        let mut cached = cell.lock().await;
        if let Some((at, counts)) = *cached {
            if at.elapsed() < ttl {
                return Ok(counts);
            }
        }
        let counts = load().await?;
        *cached = Some((Instant::now(), counts));
        Ok(counts)
    }
}

async fn load_queue_stream_counts(
    pool: &sqlx::PgPool,
    org_id: &str,
    queue_name: &str,
) -> Result<QueueStreamCounts, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        r#"
        SELECT status, COUNT(*)
        FROM jobs
        WHERE organization_id = $1 AND queue_name = $2
        GROUP BY status
        "#,
    )
    .bind(org_id)
    .bind(queue_name)
    .fetch_all(pool)
    .await?;
    let mut counts = QueueStreamCounts::default();
    for (status, count) in rows {
        add_queue_stream_count(&mut counts, &status, count);
    }
    Ok(counts)
}

/// Fold one status bucket into the `queue.stats` payload.
///
/// `scheduled` is not pending. REST `pending_jobs` and gRPC `pending` count
/// only `status = 'pending'`; a future job must not inflate this event.
fn add_queue_stream_count(counts: &mut QueueStreamCounts, status: &str, count: i64) {
    match status {
        "pending" => counts.pending += count,
        "processing" => counts.processing += count,
        "completed" => counts.completed += count,
        "failed" | "deadletter" => counts.failed += count,
        _ => {}
    }
}

/// SSE stream for queue updates
///
/// Now requires authentication and filters by organization.
/// Previously returned stats for any queue without checking org isolation.
/// A queue outside the key's scope is a 403 before the stream starts.
pub async fn sse_queue_handler(
    Path(queue_name): Path<String>,
    Extension(ctx): Extension<ApiKeyContext>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    State(state): State<AppState>,
) -> AppResult<Sse<impl Stream<Item = Result<Event, std::io::Error>>>> {
    let org_id = ctx.organization_id.clone();
    info!(queue_name = %queue_name, org_id = %org_id, "SSE connection for queue");

    let session = stream_session(&state, &headers, raw_query.as_deref(), &ctx)
        .map_err(|e| AppError::Unauthorized(e.to_string()))?;

    // Queue-scope guard: a restricted key must not stream stats for a queue outside
    // its scope. It gets the 403 the REST queue routes and the `queue` filter of
    // `/events` and `/ws` give, before the response becomes a stream. (A queue
    // inside the scope that has no jobs yet is not a 404: queues are implicit and
    // the stats are the caller's own organization's, so there is nothing to probe.)
    require_queue_access(&ctx, &queue_name)?;

    let slot = ConnectionSlot::admit(&state, RealtimeStream::Queue, &org_id)
        .await
        .map_err(|_| AppError::RateLimit("Too many SSE connections".to_string()))?;
    let mut auth = StreamAuth::new(&ctx, session, Duration::from_secs(MAX_SSE_DURATION_SECS));

    let stream = async_stream::stream! {
        let _slot = slot;

        // Flush an initial SSE comment so headers/first chunk make it past
        // proxies before the first 5s poll cycle. See sse_job_handler for context.
        yield Ok(Event::default().comment("connected"));

        loop {
            if state.shutdown.within(Duration::from_secs(SSE_QUEUE_POLL_INTERVAL_SECS)).await {
                break;
            }

            // Re-authorize (expired token, logout, revoked/expired key, deleted org,
            // narrowed scope) before this protected poll.
            match auth.recheck_if_due(&state).await {
                Ok(()) => {}
                Err(StreamEnd::AuthUnavailable) => {
                    yield Err(std::io::Error::other("SSE authorization check failed"));
                    break;
                }
                Err(end) => {
                    debug!(queue = %queue_name, reason = ?end, "SSE queue stream closing");
                    break;
                }
            }
            if !auth.allows_queue(&queue_name) {
                break;
            }

            let counts = QUEUE_STATS_CACHE
                .get_or_load(
                    &org_id,
                    &queue_name,
                    Duration::from_secs(QUEUE_STATS_CACHE_SECS),
                    || load_queue_stream_counts(state.db.pool(), &org_id, &queue_name),
                )
                .await;
            match counts {
                Ok(counts) => {
                    let event = RealtimeEvent::QueueStats {
                        queue_name: queue_name.clone(),
                        pending: counts.pending,
                        processing: counts.processing,
                        completed: counts.completed,
                        failed: counts.failed,
                        timestamp: chrono::Utc::now(),
                    };
                    let json = serde_json::to_string(&event).unwrap_or_default();
                    yield Ok(Event::default().event("queue.stats").data(json));
                }
                Err(e) => {
                    error!(error = %e, queue = %queue_name, "Database error in SSE queue stats poll");
                    yield Err(std::io::Error::other("SSE queue stats unavailable"));
                    break;
                }
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    ))
}

/// Interval between `system.health` events on the global SSE stream.
const SSE_HEALTH_INTERVAL_SECS: u64 = 10;

fn sse_event(event: &RealtimeEvent) -> Event {
    let json = serde_json::to_string(event).unwrap_or_default();
    Event::default().event(event.event_type()).data(json)
}

fn sse_channel_closed() -> Event {
    sse_event(&error_event(
        StreamEnd::ChannelClosed.message().unwrap_or_default(),
    ))
}

/// Wait for the next payload on the org pub/sub channel. Resolves to `None` once
/// the channel closes or the client was too slow; pends forever when there is no channel (no Redis).
async fn next_pubsub_payload(messages: &mut Option<OrgEvents>) -> Option<String> {
    match messages {
        Some(events) => events.next().await,
        None => std::future::pending().await,
    }
}

/// SSE stream for all events of the authenticated organization
///
/// Forwards the same Redis pub/sub events the WebSocket receives (`job.created`,
/// `job.status`, `job.completed`, `job.failed`, ...). Each is sent as a named SSE
/// event whose `data:` is the `{"type": ..., "data": {...}}` envelope documented on
/// /docs/realtime. A `system.health` event follows every 10 seconds. The optional
/// `queue`, `job_id` and `events` (comma-separated names) query parameters narrow
/// the stream, and the key's queue scope always applies.
///
/// Before 0.1.114 this stream only ever emitted `system.health`, so SSE clients
/// following the docs never saw a job event.
pub async fn sse_events_handler(
    Extension(ctx): Extension<ApiKeyContext>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<SubscribeQuery>,
    State(state): State<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>>, Refused> {
    query.check(&ctx)?;
    let events = event_names(query.events.as_deref(), true)
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;

    let org_id = ctx.organization_id.clone();
    let session = stream_session(&state, &headers, raw_query.as_deref(), &ctx)
        .map_err(|e| (StatusCode::UNAUTHORIZED, e.to_string()))?;

    // As on `/events/jobs/{id}`: a listener for a job that does not exist, or
    // that this key may not see, would wait for ever.
    if let Some(job_id) = &query.job_id {
        let queue = visible_job_queue(&state, &ctx, job_id).await.map_err(|e| {
            error!(error = %e, "Failed to look up the job of an event stream");
            let message = "Failed to look up the job".to_string();
            (StatusCode::INTERNAL_SERVER_ERROR, message)
        })?;
        let wanted: Vec<String> = query.queue_names().collect();
        let listed = |queue: &String| {
            wanted.is_empty() || wanted.iter().any(|name| name == "*" || name == queue)
        };
        if !queue.as_ref().is_some_and(listed) {
            return Err((StatusCode::NOT_FOUND, "Job not found".to_string()));
        }
    }

    // Per-org cap: the slot is released when the stream is dropped.
    let slot = ConnectionSlot::admit(&state, RealtimeStream::Events, &org_id)
        .await
        .map_err(|_| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many SSE connections".to_string(),
            )
        })?;
    let mut auth = StreamAuth::new(&ctx, session, Duration::from_secs(MAX_SSE_DURATION_SECS));

    info!(org_id = %org_id, "SSE connection for all events (authenticated)");

    let subscriptions = Subscriptions::from_query(&query);
    let channel = listen(&state, &org_id).await;

    let stream = async_stream::stream! {
        let _slot = slot;

        // Staying open with nothing but `system.health` would leave the client
        // thinking it was subscribed.
        let mut messages = match channel {
            Ok(messages) => messages,
            Err(_) => {
                yield Ok(sse_channel_closed());
                return;
            }
        };

        // Flush headers and a first chunk right away so proxies (Cloudflare) do not
        // buffer the response. See sse_job_handler.
        yield Ok(Event::default().comment("connected"));

        let health_every = Duration::from_secs(SSE_HEALTH_INTERVAL_SECS);
        let mut health = tokio::time::interval_at(Instant::now() + health_every, health_every);
        // Token expiry or the maximum stream duration, whichever is first.
        let deadline = auth.deadline;
        let mut shutdown = Box::pin(state.shutdown.begun());

        loop {
            // Health tick, a pub/sub payload, or the channel closing.
            enum SseTick {
                Health,
                Event(String),
                Closed,
            }
            let tick = tokio::select! {
                _ = &mut shutdown => break,
                _ = tokio::time::sleep_until(deadline) => {
                    debug!(org_id = %org_id, reason = ?auth.deadline_reason, "SSE events stream deadline - closing");
                    break;
                }
                _ = health.tick() => SseTick::Health,
                msg = next_pubsub_payload(&mut messages) => match msg {
                    Some(payload) => SseTick::Event(payload),
                    // The channel closed after `: connected`. Staying open and
                    // emitting only health left clients thinking they were still
                    // subscribed. End the stream so they reconnect.
                    None => SseTick::Closed,
                },
            };
            let payload: Option<String> = match tick {
                SseTick::Closed => {
                    warn!(org_id = %org_id, "SSE org event channel closed; closing");
                    yield Ok(sse_channel_closed());
                    break;
                }
                SseTick::Health => None,
                SseTick::Event(payload) => Some(payload),
            };

            // Re-authorize (expired token, logout, revoked/expired key, deleted org,
            // narrowed scope) before revealing anything, at most once per
            // SSE_AUTH_RECHECK_SECS.
            if let Err(end) = auth.recheck_if_due(&state).await {
                debug!(org_id = %org_id, reason = ?end, "SSE events stream closing");
                break;
            }

            let event = match payload {
                Some(payload) => match serde_json::from_str::<RealtimeEvent>(&payload) {
                    Ok(event)
                        if in_key_scope(&event, auth.scope())
                            && subscriptions.matches(&event)
                            && query.worker_matches(&event) => event,
                    _ => continue,
                },
                None => {
                    let db_ok = sqlx::query("SELECT 1").execute(state.db.pool()).await.is_ok();
                    let redis_ok = match state.cache {
                        Some(ref cache) => cache.ping().await.is_ok(),
                        None => false,
                    };
                    RealtimeEvent::SystemHealth {
                        database: db_ok,
                        redis: redis_ok,
                        timestamp: chrono::Utc::now(),
                    }
                }
            };

            if is_wanted(&events, &event) {
                yield Ok(sse_event(&event));
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(queue: Option<&str>, job_id: Option<&str>) -> SubscriptionFilter {
        SubscriptionFilter {
            queue: queue.map(str::to_string),
            job_id: job_id.map(str::to_string),
        }
    }

    fn job(job_id: &str, queue_name: &str) -> RealtimeEvent {
        RealtimeEvent::JobCreated {
            job_id: job_id.to_string(),
            queue_name: queue_name.to_string(),
            priority: 0,
            timestamp: chrono::Utc::now(),
        }
    }

    fn worker(worker_id: &str, queue_name: &str) -> RealtimeEvent {
        RealtimeEvent::WorkerHeartbeat {
            worker_id: worker_id.to_string(),
            queue_name: queue_name.to_string(),
            status: "draining".to_string(),
            timestamp: chrono::Utc::now(),
        }
    }

    fn command(subscriptions: &mut Subscriptions, json: &str) -> Result<bool, &'static str> {
        let session = StreamSession::default();
        let auth = StreamAuth::new(&ctx(&["a", "b", "c"]), session, Duration::from_secs(60));
        apply_client_command(subscriptions, serde_json::from_str(json).unwrap(), &auth)
    }

    /// Which of these jobs arrive: `1` and `2` in queue `a`, `3` in `b`.
    fn arriving(subscriptions: &Subscriptions) -> Vec<&'static str> {
        [("1", "a"), ("2", "a"), ("3", "b")]
            .into_iter()
            .filter(|(id, queue)| subscriptions.matches(&job(id, queue)))
            .map(|(id, _)| id)
            .collect()
    }

    #[test]
    fn subscriptions_over_the_limit_are_refused_as_a_whole() {
        let mut subscriptions = Subscriptions::default();
        subscriptions.insert(filter(Some("first"), None));
        let names: Vec<String> = (0..MAX_FILTERS_PER_SOCKET)
            .map(|n| format!("q{n}"))
            .collect();
        let wanted = || names.iter().map(|name| filter(Some(name), None));
        assert_eq!(subscriptions.install(wanted()), Err(TOO_MANY_SUBSCRIPTIONS));
        assert_eq!(subscriptions.len(), 1);

        // One that is there already does not count again.
        let mut full = Subscriptions::default();
        assert_eq!(full.install(wanted()), Ok(()));
        assert_eq!(full.install(wanted()), Ok(()));
        assert_eq!(full.len(), MAX_FILTERS_PER_SOCKET);
    }

    #[test]
    fn a_connection_gets_everything_until_it_asks_for_something() {
        let mut subscriptions = Subscriptions::default();
        assert_eq!(arriving(&subscriptions), ["1", "2", "3"]);
        command(&mut subscriptions, r#"{"cmd":"Subscribe","queue":"a"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["1", "2"]);
        command(&mut subscriptions, r#"{"cmd":"Subscribe","job_id":"3"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["1", "2", "3"]);
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe","queue":"a"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["3"]);
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe","job_id":"3"}"#).unwrap();
        assert!(arriving(&subscriptions).is_empty());
    }

    #[test]
    fn an_unsubscribe_takes_what_its_fields_fit() {
        let both = r#"{"cmd":"Subscribe","queue":"a","job_id":"1"}"#;
        let mut subscriptions = Subscriptions::default();
        command(&mut subscriptions, both).unwrap();
        assert_eq!(arriving(&subscriptions), ["1"]);
        // The queue alone is another subscription, and takes the job along.
        command(&mut subscriptions, r#"{"cmd":"Subscribe","queue":"a"}"#).unwrap();
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe","job_id":"1"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["1", "2"]);
        command(&mut subscriptions, both).unwrap();
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe","queue":"a"}"#).unwrap();
        assert_eq!(subscriptions.len(), 0);
        // One that fits nothing changes nothing.
        command(&mut subscriptions, both).unwrap();
        command(
            &mut subscriptions,
            r#"{"cmd":"Unsubscribe","queue":"b","job_id":"1"}"#,
        )
        .unwrap();
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["1"]);
    }

    /// The SDKs send a subscribe without a name for "all events", and also for a
    /// filter the server does not have.
    #[test]
    fn a_subscribe_without_a_name_is_everything_while_there_is_no_other() {
        let mut subscriptions = Subscriptions::default();
        let nothing = r#"{"cmd":"Subscribe","queue":null,"job_id":""}"#;
        command(&mut subscriptions, nothing).unwrap();
        command(&mut subscriptions, r#"{"cmd":"Subscribe","queue":"b"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["3"]);
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe","queue":"b"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["1", "2", "3"]);
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe"}"#).unwrap();
        assert!(arriving(&subscriptions).is_empty());
    }

    #[test]
    fn a_star_is_every_queue() {
        let mut subscriptions = Subscriptions::default();
        command(
            &mut subscriptions,
            r#"{"cmd":"Subscribe","queues":["a","*"]}"#,
        )
        .unwrap();
        assert_eq!(arriving(&subscriptions), ["1", "2", "3"]);
        command(&mut subscriptions, r#"{"cmd":"Unsubscribe","queue":"*"}"#).unwrap();
        assert_eq!(arriving(&subscriptions), ["1", "2"]);
        // It never matched as a part of a name.
        assert!(command(&mut subscriptions, r#"{"cmd":"Subscribe","queue":"a*"}"#).is_err());
    }

    /// It asked for a queue the key may not see, not for all the others.
    #[test]
    fn a_queue_out_of_scope_is_not_every_queue() {
        let mut subscriptions = Subscriptions::default();
        command(&mut subscriptions, r#"{"cmd":"Subscribe","queue":"x"}"#).unwrap();
        assert!(arriving(&subscriptions).is_empty());
    }

    #[test]
    fn the_filters_of_the_url() {
        let query = |queue: Option<&str>, queues: Option<&str>, job: Option<&str>| {
            Subscriptions::from_query(&SubscribeQuery {
                queue: queue.map(str::to_string),
                queues: queues.map(str::to_string),
                job_id: job.map(str::to_string),
                ..SubscribeQuery::default()
            })
        };
        assert_eq!(arriving(&query(None, None, None)), ["1", "2", "3"]);
        assert_eq!(arriving(&query(Some("*"), None, None)), ["1", "2", "3"]);
        assert_eq!(arriving(&query(Some("b"), None, None)), ["3"]);
        assert_eq!(arriving(&query(None, Some("a,b"), None)), ["1", "2", "3"]);
        assert_eq!(arriving(&query(Some("a"), Some("c"), None)), ["1", "2"]);
        assert_eq!(arriving(&query(None, None, Some("2"))), ["2"]);
        assert_eq!(arriving(&query(Some("*"), None, Some("2"))), ["2"]);
        assert!(arriving(&query(Some("b"), None, Some("2"))).is_empty());
    }

    #[test]
    fn worker_events_follow_the_queue_and_the_scope() {
        let subscriptions = {
            let mut only_a = Subscriptions::default();
            only_a.insert(filter(Some("a"), None));
            only_a
        };
        assert!(subscriptions.matches(&worker("w", "a")));
        assert!(!subscriptions.matches(&worker("w", "b")));
        let scope = vec!["a".to_string()];
        assert!(in_key_scope(&worker("w", "a"), &scope));
        assert!(!in_key_scope(&worker("w", "b"), &scope));
        assert!(!in_key_scope(&job("1", "b"), &scope));

        let query = SubscribeQuery {
            worker_id: Some("w".to_string()),
            ..SubscribeQuery::default()
        };
        assert!(query.worker_matches(&worker("w", "a")));
        assert!(!query.worker_matches(&worker("v", "a")));
        assert!(!query.worker_matches(&job("1", "a")));
    }

    #[test]
    fn event_names_are_checked() {
        let names = |raw: &str| event_names(Some(raw), false);
        assert_eq!(event_names(None, false), Ok(None));
        assert_eq!(names("*"), Ok(None));
        assert_eq!(names("job.failed,*"), Ok(None));
        let status = Ok(Some(vec!["job.status".to_string()]));
        assert_eq!(names("job.status"), status);
        assert_eq!(names(" Job.Status_Changed ,"), status);
        // An SDK constant next to a name that is sent.
        assert_eq!(names("job.started,job.status"), status);
        for silent in ["", ",", "job.started", "queue.stats", "system.health"] {
            assert!(names(silent).is_err(), "{silent:?}");
        }
        let unknown = names("job.created,jobs.failed").unwrap_err();
        assert!(unknown.contains("'jobs.failed'"), "{unknown}");
        assert!(unknown.contains("job.status, job.completed"), "{unknown}");
        let health = vec!["system.health".to_string()];
        assert_eq!(event_names(Some("system.health"), true), Ok(Some(health)));
    }

    #[test]
    fn test_queue_filter_counts_characters_not_bytes() {
        let name = "\u{6f22}".repeat(100);
        assert_eq!(name.len(), 300);
        assert!(validate_queue_filter(&name).is_ok());
        assert!(validate_queue_filter(&"a".repeat(101)).is_err());
        assert!(validate_queue_filter("").is_err());
    }

    #[test]
    fn test_client_command_deserialization() {
        let json = r#"{"cmd":"Subscribe","queue":"emails","job_id":null}"#;
        let cmd: ClientCommand = serde_json::from_str(json).unwrap();
        match cmd {
            ClientCommand::Subscribe { queues, job_id } => {
                assert_eq!(queues, vec!["emails".to_string()]);
                assert!(job_id.is_none());
            }
            _ => panic!("Wrong command type"),
        }

        let json = r#"{"cmd":"Ping"}"#;
        let cmd: ClientCommand = serde_json::from_str(json).unwrap();
        assert!(matches!(cmd, ClientCommand::Ping));

        // Go/Python/PHP send a lowercase cmd. PHP includes null for the field
        // it is not setting; that must not become a filter value.
        let json = r#"{"cmd":"subscribe","queue":null,"job_id":"job-1"}"#;
        let cmd: ClientCommand = serde_json::from_str(json).unwrap();
        match cmd {
            ClientCommand::Subscribe { queues, job_id } => {
                assert!(queues.is_empty());
                assert_eq!(job_id.as_deref(), Some("job-1"));
            }
            _ => panic!("Wrong command type"),
        }

        // Docs quickstart: type + queues, not cmd + queue.
        let json = r#"{"type":"subscribe","queues":["emails","billing"]}"#;
        let cmd: ClientCommand = serde_json::from_str(json).unwrap();
        match cmd {
            ClientCommand::Subscribe { queues, job_id } => {
                assert_eq!(queues, vec!["emails".to_string(), "billing".to_string()]);
                assert!(job_id.is_none());
            }
            _ => panic!("Wrong command type"),
        }

        let json = r#"{"cmd":"ping"}"#;
        let cmd: ClientCommand = serde_json::from_str(json).unwrap();
        assert!(matches!(cmd, ClientCommand::Ping));
    }

    fn ctx(queues: &[&str]) -> ApiKeyContext {
        ApiKeyContext {
            api_key_id: "key".to_string(),
            organization_id: "org".to_string(),
            queues: queues.iter().map(|q| q.to_string()).collect(),
            rate_limit: None,
        }
    }

    // BEFLOW-13: a stream ends at the earlier of token expiry and its maximum age.
    #[tokio::test]
    async fn test_stream_deadline_is_token_expiry_or_max_age() {
        let max_age = Duration::from_secs(3600);
        let now = chrono::Utc::now().timestamp();

        let key_stream = StreamAuth::new(&ctx(&[]), StreamSession::default(), max_age);
        assert_eq!(key_stream.deadline_reason, StreamEnd::MaxAge);
        assert!(key_stream.deadline > Instant::now() + Duration::from_secs(3590));

        let short_token = StreamSession {
            valid_until: Some(now + 60),
            ..StreamSession::default()
        };
        let auth = StreamAuth::new(&ctx(&[]), short_token, max_age);
        assert_eq!(auth.deadline_reason, StreamEnd::TokenExpired);
        assert!(auth.deadline <= Instant::now() + Duration::from_secs(61));

        let long_token = StreamSession {
            valid_until: Some(now + 86_400),
            ..StreamSession::default()
        };
        let auth = StreamAuth::new(&ctx(&[]), long_token, max_age);
        assert_eq!(auth.deadline_reason, StreamEnd::MaxAge);

        let expired = StreamSession {
            valid_until: Some(now - 5),
            ..StreamSession::default()
        };
        let auth = StreamAuth::new(&ctx(&[]), expired, max_age);
        assert_eq!(auth.deadline_reason, StreamEnd::TokenExpired);
        assert!(auth.deadline <= Instant::now());

        let scoped = StreamAuth::new(&ctx(&["emails"]), StreamSession::default(), max_age);
        assert!(scoped.allows_queue("emails"));
        assert!(!scoped.allows_queue("billing"));
    }

    // BEFLOW-15: queue streams of one (org, queue) share one aggregate per TTL
    // instead of each running it every poll.
    #[tokio::test]
    async fn test_queue_stats_cache_shares_one_load_per_queue_and_ttl() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = QueueStatsCache::default();
        let loads = AtomicUsize::new(0);
        let load = || async {
            let n = loads.fetch_add(1, Ordering::SeqCst) as i64 + 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok::<_, ()>(QueueStreamCounts {
                pending: n,
                ..QueueStreamCounts::default()
            })
        };
        let ttl = Duration::from_millis(300);

        // Ten streams polling at once wait for one load.
        let results = futures::future::join_all(
            (0..10).map(|_| cache.get_or_load("org", "emails", ttl, load)),
        )
        .await;
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert!(results.iter().all(|r| r
            == &Ok(QueueStreamCounts {
                pending: 1,
                ..QueueStreamCounts::default()
            })));

        // Within the TTL the cached counts are served.
        cache.get_or_load("org", "emails", ttl, load).await.unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        // Other queues and other orgs are separate entries.
        cache
            .get_or_load("org", "billing", ttl, load)
            .await
            .unwrap();
        cache
            .get_or_load("other-org", "emails", ttl, load)
            .await
            .unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 3);

        // After the TTL the aggregate is loaded again.
        tokio::time::sleep(ttl).await;
        let fresh = cache.get_or_load("org", "emails", ttl, load).await.unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 4);
        assert_eq!(fresh.pending, 4);

        // A failed load is not cached.
        let failing = || async { Err::<QueueStreamCounts, ()>(()) };
        tokio::time::sleep(ttl).await;
        assert!(cache
            .get_or_load("org", "emails", ttl, failing)
            .await
            .is_err());
        cache.get_or_load("org", "emails", ttl, load).await.unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn queue_stream_counts_do_not_treat_scheduled_as_pending() {
        let mut counts = QueueStreamCounts::default();
        add_queue_stream_count(&mut counts, "scheduled", 4);
        add_queue_stream_count(&mut counts, "pending", 1);
        add_queue_stream_count(&mut counts, "processing", 2);
        add_queue_stream_count(&mut counts, "completed", 3);
        add_queue_stream_count(&mut counts, "deadletter", 5);
        add_queue_stream_count(&mut counts, "failed", 6);
        assert_eq!(
            counts,
            QueueStreamCounts {
                pending: 1,
                processing: 2,
                completed: 3,
                failed: 11,
            }
        );
    }
}
