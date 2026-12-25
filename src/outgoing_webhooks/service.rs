//! Outgoing webhooks: an event is stored as one delivery for each webhook that
//! wants it, and the servers send what is stored.
//!
//! `outgoing_webhook_deliveries` is the queue. A row waits while `next_attempt_at`
//! is set, and is due when that time has come. A server takes a due row by
//! stamping `retry_claimed_at` and raising `retry_claim_token`, sends it, and
//! writes the outcome only if the token is still its own. So two servers never
//! send one attempt at the same time, and a restart loses nothing: what a dead
//! server had taken is due again after two minutes. The receiver may have
//! got that attempt, so a delivery arrives at least once, always with the same id.
//!
//! The webhook a job carries (`completion_webhook`) goes the same way. Its row has
//! no `webhook_id` but the URL itself, and nobody can read it: it is deleted when
//! it is settled.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Client;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};
use tracing::{debug, error, info, warn};

use super::events;
use super::format::body_for;
use crate::config::EmailSettings;
use crate::models::WebhookFormat;
use crate::security::{
    build_outbound_http_client, validate_webhook_url as validate_url_ssrf, UrlValidationOptions,
};
use crate::shutdown::Shutdown;

/// Failed deliveries in a row after which a webhook may be switched off. They must
/// span [`AUTO_DISABLE_HOURS`] too: twenty events fail within seconds when a busy
/// receiver restarts.
pub const AUTO_DISABLE_FAILURE_THRESHOLD: i32 = 20;

/// How long the failures of [`AUTO_DISABLE_FAILURE_THRESHOLD`] must have lasted.
pub const AUTO_DISABLE_HOURS: i32 = 24;

/// `last_status` of a webhook that was switched off, so the user can tell it from
/// one they disabled.
pub const AUTO_DISABLED_STATUS: &str = "auto_disabled";

/// Bytes of the receiver's answer kept in a delivery's `response_body`.
pub const MAX_STORED_RESPONSE_BODY_BYTES: usize = 1024;

/// Characters of error text kept in a delivery's `error`.
const MAX_STORED_ERROR_CHARS: usize = 1024;

/// Upper bound on requests in flight, whatever the configuration says.
const MAX_SENDERS: usize = 1024;

/// Upper bound on the events that wait in memory to be stored.
const MAX_QUEUE_CAPACITY: usize = 1 << 20;

/// Deliveries one webhook (or one organization's jobs) may have waiting. Past it
/// new ones are dropped: a dead receiver would fill the disk for a day.
pub const MAX_WAITING_DELIVERIES: i64 = 10_000;

/// Tasks that store events. A burst must not take the connections that requests
/// are waiting for.
const STORING_TASKS: usize = 4;

/// How long one sweep may wait, in all its waits together, for places for its
/// events. Well under the two minutes after which `/health` reports the scheduler
/// as stalled, and the minute after which a deletion counts as abandoned.
const SWEEP_PATIENCE: Duration = Duration::from_secs(15);

/// Seconds to wait after the failed attempts 1 to 4: five attempts in 31 minutes.
/// The first retry comes soon for a receiver that restarts.
const RETRY_DELAYS_SECS: [u32; 4] = [10, 60, 300, 1500];

/// The wait after every later attempt, where the settings allow more than five.
const LATER_RETRY_DELAY_SECS: u32 = 3600;

/// How often a server looks for retries that are due and for deliveries that
/// another server left behind. Its own new ones it knows about at once.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// How often deliveries are closed that nobody wants any more.
const CLOSE_UNWANTED_EVERY: Duration = Duration::from_secs(60);

/// User agents of the two kinds.
const ORG_WEBHOOK_USER_AGENT: &str = "Spooled-OutgoingWebhook/1.0";
const COMPLETION_WEBHOOK_USER_AGENT: &str = "Spooled-CompletionWebhook/1.0";

/// Manual retries stop here. The HTTP handler reports the same cap.
pub const MAX_MANUAL_RETRY_ATTEMPTS: i32 = 10;

/// A delivery is being sent at this moment, so a manual retry does not send it.
#[derive(Debug)]
pub struct RetryInProgress;

impl std::fmt::Display for RetryInProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("A retry of this delivery is already in progress")
    }
}

impl std::error::Error for RetryInProgress {}

/// Whether nobody is sending the row `d`. Two minutes are well past the 10 seconds
/// that a request may take: the server that took it is gone.
macro_rules! is_free {
    () => {
        "(d.retry_claimed_at IS NULL OR d.retry_claimed_at < NOW() - INTERVAL '2 minutes')"
    };
}

/// Whether the row `d` is due and nobody is sending it.
macro_rules! is_due {
    () => {
        concat!(
            "d.next_attempt_at <= NOW() AND d.status <> 'success' AND ",
            is_free!()
        )
    };
}

/// Take a delivery `d` for sending, and what a request needs from it and from its
/// webhook `w`. The current URL, secret and format apply to every attempt.
macro_rules! taken {
    () => {
        "RETURNING d.id, d.webhook_id, COALESCE(d.webhook_id, d.organization_id) AS lane, \
                   d.event, d.payload, d.created_at, d.attempts, d.manual_attempts, \
                   d.retry_claim_token, COALESCE(w.url, d.url) AS url, \
                   COALESCE(w.secret, d.secret) AS secret, w.format"
    };
}

/// Take up to `$1` due deliveries. `$2` and `$3`: the lanes with requests in
/// flight here, and how many. `$4`: how many a lane may have.
///
/// A lane is a webhook, or the jobs of one organization. `lanes` steps through the
/// index from one lane with waiting deliveries to the next, so a long backlog of
/// one costs nothing. The lane with the fewest requests in flight comes first:
/// by time alone, a few receivers that never answer would keep everybody waiting
/// until their backlogs are done.
const TAKE_DUE_SQL: &str = concat!(
    r#"
    WITH RECURSIVE lanes AS (
        (SELECT COALESCE(webhook_id, organization_id) AS lane
         FROM outgoing_webhook_deliveries
         WHERE next_attempt_at IS NOT NULL
         ORDER BY COALESCE(webhook_id, organization_id)
         LIMIT 1)
        UNION ALL
        SELECT (SELECT COALESCE(d.webhook_id, d.organization_id)
                FROM outgoing_webhook_deliveries d
                WHERE d.next_attempt_at IS NOT NULL
                  AND COALESCE(d.webhook_id, d.organization_id) > lanes.lane
                ORDER BY COALESCE(d.webhook_id, d.organization_id)
                LIMIT 1)
        FROM lanes
        WHERE lanes.lane IS NOT NULL
    ),
    due AS MATERIALIZED (
        SELECT next.id
        FROM lanes
        LEFT JOIN outgoing_webhooks w ON w.id = lanes.lane
        LEFT JOIN UNNEST($2::TEXT[], $3::INT[]) AS busy(lane, requests) ON busy.lane = lanes.lane
        CROSS JOIN LATERAL (
            SELECT d.id, d.next_attempt_at
            FROM outgoing_webhook_deliveries d
            WHERE COALESCE(d.webhook_id, d.organization_id) = lanes.lane
              AND (w.id IS NULL OR (w.enabled AND d.event = ANY(w.events)))
              AND "#,
    is_due!(),
    r#"
            ORDER BY d.next_attempt_at
            LIMIT GREATEST($4 - COALESCE(busy.requests, 0), 0)
        ) next
        ORDER BY COALESCE(busy.requests, 0)
                 + ROW_NUMBER() OVER (PARTITION BY lanes.lane ORDER BY next.next_attempt_at),
                 random()
        LIMIT $1
    ),
    free AS MATERIALIZED (
        SELECT d.id, d.webhook_id
        FROM outgoing_webhook_deliveries d
        WHERE d.id IN (SELECT id FROM due) AND "#,
    is_due!(),
    r#"
        FOR UPDATE SKIP LOCKED
    )
    UPDATE outgoing_webhook_deliveries d
    SET attempts = d.attempts + 1,
        retry_claim_token = d.retry_claim_token + 1,
        retry_claimed_at = NOW()
    FROM free
    LEFT JOIN outgoing_webhooks w ON w.id = free.webhook_id
    WHERE d.id = free.id
    "#,
    taken!()
);

/// Take one delivery for a manual retry, due or not. The attempts the server
/// still plans stay planned.
const TAKE_ONE_SQL: &str = concat!(
    r#"
    UPDATE outgoing_webhook_deliveries d
    SET attempts = d.attempts + 1,
        manual_attempts = d.manual_attempts + 1,
        retry_claim_token = d.retry_claim_token + 1,
        retry_claimed_at = NOW()
    FROM outgoing_webhooks w
    WHERE d.id = $1
      AND w.id = d.webhook_id
      AND d.status <> 'success'
      AND d.attempts < $2
      AND "#,
    is_free!(),
    " ",
    taken!()
);

/// Close the waiting deliveries of webhooks that were disabled, or that no longer
/// subscribe to the event. They can be retried by hand.
const CLOSE_UNWANTED_SQL: &str = concat!(
    r#"
    UPDATE outgoing_webhook_deliveries d
    SET status = CASE WHEN d.status = 'success' THEN d.status ELSE 'failed' END,
        error = CASE WHEN d.status = 'success' THEN d.error
                     ELSE COALESCE(d.error, 'Not sent: the webhook was disabled or no longer subscribes to this event')
                END,
        next_attempt_at = NULL
    FROM outgoing_webhooks w
    WHERE w.id = d.webhook_id
      AND d.next_attempt_at IS NOT NULL
      AND (NOT w.enabled OR NOT d.event = ANY(w.events))
      AND "#,
    is_free!()
);

/// Bounds on outgoing deliveries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryLimits {
    /// Requests in flight in this process.
    pub max_concurrent: usize,
    /// Events that wait in memory to be stored. Past this, new ones are dropped
    /// and counted ([`OutgoingWebhookService::deliveries_dropped`]).
    pub queue_capacity: usize,
    /// Requests in flight to one webhook, or for the jobs of one organization.
    pub per_webhook_concurrency: usize,
}

impl DeliveryLimits {
    /// Limits derived from `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES`: room for
    /// 16 events per request slot, and one webhook gets at most a quarter of the
    /// slots.
    pub fn from_concurrency(max_concurrent: usize) -> Self {
        let max_concurrent = max_concurrent.clamp(1, MAX_SENDERS);
        Self {
            max_concurrent,
            queue_capacity: max_concurrent * 16,
            per_webhook_concurrency: (max_concurrent / 4).max(1),
        }
    }

    fn normalized(self) -> Self {
        let max_concurrent = self.max_concurrent.clamp(1, MAX_SENDERS);
        Self {
            max_concurrent,
            queue_capacity: self.queue_capacity.clamp(1, MAX_QUEUE_CAPACITY),
            per_webhook_concurrency: self.per_webhook_concurrency.clamp(1, max_concurrent),
        }
    }
}

/// Stores events and sends the deliveries they become (see the module's text).
#[derive(Clone)]
pub struct OutgoingWebhookService {
    inner: Arc<Inner>,
    /// Where the events go in a copy that holds them back
    /// ([`OutgoingWebhookService::holding`]).
    held: Option<Arc<Mutex<Vec<Event>>>>,
}

struct Inner {
    pool: PgPool,
    client: Client,
    max_attempts: i32,
    limits: DeliveryLimits,
    /// Requests in flight, manual retries and tests included. Nothing holds a slot
    /// while it waits for a retry.
    slots: Arc<Semaphore>,
    /// Requests in flight by lane (see [`TAKE_DUE_SQL`]).
    busy: Mutex<HashMap<String, i32>>,
    /// One permit for each event that is not stored yet.
    room: Arc<Semaphore>,
    /// The places of the sweeps, which may wait for one. They are places of their
    /// own: somebody who waits gets every place that becomes free, and a request,
    /// which does not wait, would find none as long as a sweep is busy.
    sweep_room: Arc<Semaphore>,
    /// As large as both rooms, and every event in it holds a permit, so a send never
    /// finds it full.
    queue_tx: mpsc::Sender<Queued>,
    queue_rx: tokio::sync::Mutex<mpsc::Receiver<Queued>>,
    /// Something is due, or a slot is free again.
    wake: Notify,
    stopping: Shutdown,
    /// The tasks start on first use: a runtime is guaranteed there, not in `new`.
    started: OnceLock<()>,
    dropped: AtomicU64,
    completions_dropped: AtomicU64,
    /// How to tell an organization that its webhook was switched off.
    mail: OnceLock<EmailSettings>,
}

/// An event on its way into the table.
struct Queued {
    event: Event,
    _room: OwnedSemaphorePermit,
}

/// What is left of the time that one sweep may wait for places ([`SWEEP_PATIENCE`]).
pub struct Patience {
    left: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            left: SWEEP_PATIENCE,
        }
    }
}

impl Patience {
    /// How long the sweep has waited so far.
    pub fn waited(&self) -> Duration {
        SWEEP_PATIENCE.saturating_sub(self.left)
    }
}

/// The events of each organization in their order, and the organizations in turn. If
/// the time for waiting is not enough, it is for the one with thousands of events
/// that it is not, and not for those that come after it.
fn take_turns(events: Vec<Event>) -> Vec<Event> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut turns: Vec<(usize, Event)> = events
        .into_iter()
        .map(|event| {
            let turn = seen.entry(event.organization_id.clone()).or_default();
            *turn += 1;
            (*turn, event)
        })
        .collect();
    turns.sort_by_key(|(turn, _)| *turn);
    turns.into_iter().map(|(_, event)| event).collect()
}

/// Something that happened, and who hears of it.
pub(crate) struct Event {
    /// The ids of the deliveries follow from it, so storing the event twice, after
    /// an answer that was lost, stores one delivery.
    id: uuid::Uuid,
    organization_id: String,
    name: String,
    resource_id: String,
    data: Value,
    created_at: DateTime<Utc>,
    /// The webhook of the job itself; `None`: the organization's webhooks.
    completion: Option<CompletionTarget>,
}

struct CompletionTarget {
    url: String,
    secret: Option<String>,
}

impl Event {
    pub(crate) fn new(
        organization_id: String,
        name: String,
        resource_id: String,
        data: Value,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            organization_id,
            name,
            resource_id,
            data,
            created_at: Utc::now(),
            completion: None,
        }
    }

    /// The event this one implies ([`events::implied_event`]: a dead-lettering
    /// `job.failed` is also a `job.deadlettered`), with the same data.
    fn implied(&self) -> Option<Self> {
        let implied = events::implied_event(&self.name, &self.data)?;
        Some(Self::new(
            self.organization_id.clone(),
            implied.to_string(),
            self.resource_id.clone(),
            self.data.clone(),
        ))
    }

    /// The id of the delivery to one webhook.
    fn delivery_id(&self, webhook_id: &str) -> uuid::Uuid {
        let digest = Sha256::new()
            .chain_update(self.id.as_bytes())
            .chain_update(webhook_id)
            .finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        uuid::Builder::from_random_bytes(bytes).into_uuid()
    }

    fn envelope(&self, delivery_id: uuid::Uuid) -> Value {
        json!({
            "id": delivery_id,
            "event": self.name,
            "created_at": self.created_at,
            "data": self.data,
        })
    }
}

/// A delivery this server is about to send.
#[derive(sqlx::FromRow)]
struct Taken {
    id: String,
    webhook_id: Option<String>,
    lane: String,
    event: String,
    payload: Value,
    created_at: DateTime<Utc>,
    attempts: i32,
    manual_attempts: i32,
    retry_claim_token: i64,
    url: Option<String>,
    secret: Option<String>,
    format: Option<String>,
}

impl Taken {
    /// What is stored is the envelope. Very old rows have only its `data`.
    fn envelope(&self) -> Value {
        if self.payload.get("event").is_some() && self.payload.get("data").is_some() {
            return self.payload.clone();
        }
        json!({
            "id": self.id,
            "event": self.event,
            "created_at": self.created_at,
            "data": self.payload,
        })
    }
}

/// What came of one attempt.
struct Outcome {
    /// `None` when no response arrived.
    status_code: Option<i32>,
    /// The start of the receiver's answer.
    response_body: Option<String>,
    /// Why it failed; `None`: delivered.
    error: Option<String>,
    /// The URL or the secret cannot be used, so trying again cannot help.
    hopeless: bool,
}

impl Outcome {
    fn failed(text: String) -> Self {
        Self {
            status_code: None,
            response_body: None,
            error: Some(clean_text(text, MAX_STORED_ERROR_CHARS)),
            hopeless: false,
        }
    }

    fn hopeless(text: String) -> Self {
        Self {
            hopeless: true,
            ..Self::failed(text)
        }
    }

    fn delivered(&self) -> bool {
        self.error.is_none()
    }
}

/// The wait after the `made`th automatic attempt has failed.
fn retry_delay_secs(made: i32) -> u32 {
    usize::try_from(made - 1)
        .ok()
        .and_then(|index| RETRY_DELAYS_SECS.get(index).copied())
        .unwrap_or(LATER_RETRY_DELAY_SECS)
}

/// The places for the events of sweeps, beside those of `queue_capacity`: enough to
/// keep the storing tasks busy.
fn sweep_places(limits: DeliveryLimits) -> usize {
    (limits.queue_capacity / 4).max(1)
}

impl OutgoingWebhookService {
    pub fn new(pool: PgPool, max_attempts: i32, max_concurrent_deliveries: usize) -> Self {
        Self::with_limits(
            pool,
            max_attempts,
            DeliveryLimits::from_concurrency(max_concurrent_deliveries),
        )
    }

    pub fn with_limits(pool: PgPool, max_attempts: i32, limits: DeliveryLimits) -> Self {
        let limits = limits.normalized();
        // SECURITY: Never fall back to a default client. A default client may have no timeouts
        // and will follow redirects, increasing SSRF/DoS risk.
        let client = build_outbound_http_client(
            Duration::from_secs(10),
            Duration::from_secs(5),
            ORG_WEBHOOK_USER_AGENT,
        );
        let sweep_places = sweep_places(limits);
        let (queue_tx, queue_rx) = mpsc::channel(limits.queue_capacity + sweep_places);
        Self {
            held: None,
            inner: Arc::new(Inner {
                pool,
                client,
                max_attempts: max_attempts.max(1),
                limits,
                slots: Arc::new(Semaphore::new(limits.max_concurrent)),
                busy: Mutex::new(HashMap::new()),
                room: Arc::new(Semaphore::new(limits.queue_capacity)),
                sweep_room: Arc::new(Semaphore::new(sweep_places)),
                queue_tx,
                queue_rx: tokio::sync::Mutex::new(queue_rx),
                wake: Notify::new(),
                stopping: Shutdown::default(),
                started: OnceLock::new(),
                dropped: AtomicU64::new(0),
                completions_dropped: AtomicU64::new(0),
                mail: OnceLock::new(),
            }),
        }
    }

    /// Mail the organization when its webhook is switched off after repeated failures.
    pub fn send_notices_with(&self, settings: EmailSettings) {
        let _ = self.inner.mail.set(settings);
    }

    pub fn limits(&self) -> DeliveryLimits {
        self.inner.limits
    }

    /// Requests in flight.
    pub fn deliveries_in_flight(&self) -> usize {
        self.inner
            .limits
            .max_concurrent
            .saturating_sub(self.inner.slots.available_permits())
    }

    /// Events that are not stored yet.
    pub fn deliveries_queued(&self) -> usize {
        let inner = &self.inner;
        (inner.limits.queue_capacity + sweep_places(inner.limits))
            .saturating_sub(inner.room.available_permits() + inner.sweep_room.available_permits())
    }

    /// Events and deliveries for organizations' webhooks that were dropped, since
    /// start: too many events at once, a webhook with too many waiting, or a
    /// database that could not store them.
    pub fn deliveries_dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }

    /// The same for the webhooks that jobs carry.
    pub fn completions_dropped(&self) -> u64 {
        self.inner.completions_dropped.load(Ordering::Relaxed)
    }

    /// Send what is waiting, from before this start too. The first event starts it
    /// as well.
    pub fn start(&self) {
        self.inner.ensure_started();
    }

    /// Take no more deliveries, and end the waiting of sweeps. What is stored stays
    /// for the next server.
    pub fn stop_sending(&self) {
        self.inner.stopping.begin();
        self.inner.wake.notify_one();
    }

    /// Wait until every event is stored and no request is in flight. For the end of
    /// the process, after [`Self::stop_sending`].
    pub async fn finish(&self) {
        let all = |permits: usize| u32::try_from(permits).unwrap_or(u32::MAX);
        let (inner, limits) = (&self.inner, self.inner.limits);
        // Events that wait for a place come first.
        inner.stopping.released().await;
        let _stored = inner.room.acquire_many(all(limits.queue_capacity)).await;
        let _swept = inner
            .sweep_room
            .acquire_many(all(sweep_places(limits)))
            .await;
        let _sent = inner.slots.acquire_many(all(limits.max_concurrent)).await;
    }

    /// Tell an organization's webhooks of an event.
    ///
    /// Never blocks: the event waits in memory for the moment it takes to store it,
    /// or is dropped (and counted) when too many are waiting.
    pub fn spawn_dispatch(
        &self,
        organization_id: String,
        event: String,
        resource_id: String,
        payload: Value,
    ) {
        let event = Event::new(organization_id, event, resource_id, payload);
        let implied = event.implied();
        self.queue(event);
        if let Some(implied) = implied {
            self.queue(implied);
        }
    }

    fn queue(&self, event: Event) {
        match &self.held {
            Some(held) => held.lock().unwrap_or_else(|e| e.into_inner()).push(event),
            None => self.inner.queue(event),
        }
    }

    /// A copy that keeps its events until [`Self::queue_held`]. For whoever changes
    /// many jobs at once: [`Self::spawn_dispatch`] drops what finds no place.
    pub fn holding(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            held: Some(Arc::default()),
        }
    }

    /// Queue the events of a copy from [`Self::holding`], and wait for places while
    /// `patience` lasts. After that, and once the server stops, an event that finds
    /// no place is dropped and counted.
    ///
    /// Not inside a transaction or with a lock: the events ahead may be waiting for a
    /// database that is away.
    pub async fn queue_held(&self, patience: &mut Patience) {
        let _hold = self.inner.stopping.hold();
        let Some(held) = &self.held else { return };
        let events = std::mem::take(&mut *held.lock().unwrap_or_else(|e| e.into_inner()));
        for event in take_turns(events) {
            self.inner.queue_patiently(event, patience).await;
        }
    }

    /// [`Self::queue_held`] in a task of its own, for a request, which need not wait.
    /// [`Self::finish`] waits for it.
    pub fn spawn_queue_held(self) {
        let hold = self.inner.stopping.hold();
        tokio::spawn(async move {
            self.queue_held(&mut Patience::default()).await;
            drop(hold);
        });
    }

    /// Tell the URL a job carries (`completion_webhook`) that the job has ended.
    /// Signed like the organization's webhooks when there is a secret.
    pub fn spawn_completion(
        &self,
        organization_id: &str,
        url: String,
        event: String,
        payload: Value,
        secret: Option<String>,
    ) {
        let mut event = Event::new(organization_id.to_string(), event, String::new(), payload);
        event.completion = Some(CompletionTarget { url, secret });
        self.queue(event);
    }

    /// Store an event for an organization's webhooks and return when that is done.
    pub async fn dispatch_event(
        &self,
        event: String,
        resource_id: &str,
        payload: Value,
        organization_id: &str,
    ) -> Result<()> {
        let event = Event::new(
            organization_id.to_string(),
            event,
            resource_id.to_string(),
            payload,
        );
        let mut conn = self.inner.pool.acquire().await?;
        self.store(&mut conn, &event).await?;
        drop(conn);
        self.wake();
        Ok(())
    }

    /// Store an event, and the one it implies, on the caller's connection. Call
    /// [`Self::wake`] when the transaction is committed.
    pub(crate) async fn store(
        &self,
        conn: &mut PgConnection,
        event: &Event,
    ) -> Result<(), sqlx::Error> {
        self.inner.store(conn, event).await?;
        if let Some(implied) = event.implied() {
            self.inner.store(conn, &implied).await?;
        }
        Ok(())
    }

    /// Look for due deliveries now.
    pub(crate) fn wake(&self) {
        self.inner.ensure_started();
        self.inner.wake.notify_one();
    }

    /// Send a delivery now, whatever is planned for it. `Ok(true)`: it is delivered.
    pub async fn retry_delivery(&self, delivery_id: uuid::Uuid) -> Result<bool> {
        let inner = Arc::clone(&self.inner);
        // The slot first: a wait for one must not hold the delivery.
        let slot = Arc::clone(&inner.slots)
            .acquire_owned()
            .await
            .context("Outgoing webhooks have stopped")?;
        let taken: Option<Taken> = sqlx::query_as(TAKE_ONE_SQL)
            .bind(delivery_id.to_string())
            .bind(MAX_MANUAL_RETRY_ATTEMPTS)
            .fetch_optional(&inner.pool)
            .await?;
        let Some(taken) = taken else {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM outgoing_webhook_deliveries WHERE id = $1")
                    .bind(delivery_id.to_string())
                    .fetch_optional(&inner.pool)
                    .await?;
            return match status.as_deref() {
                None => Err(anyhow::anyhow!("Delivery not found")),
                Some("success") => Ok(true),
                Some(_) => Err(RetryInProgress.into()),
            };
        };
        // On its own task: a client that hangs up must not leave the delivery
        // taken and without an outcome.
        let sent = tokio::spawn(async move {
            let _slot = slot;
            inner.deliver(&taken, true).await
        });
        sent.await.context("The delivery was not finished")
    }

    /// A request slot, for the test of a webhook.
    pub(crate) async fn request_slot(&self) -> Result<OwnedSemaphorePermit> {
        Arc::clone(&self.inner.slots)
            .acquire_owned()
            .await
            .context("Outgoing webhooks have stopped")
    }
}

impl Inner {
    fn ensure_started(self: &Arc<Self>) {
        self.started.get_or_init(|| {
            for _ in 0..STORING_TASKS {
                let inner = Arc::clone(self);
                tokio::spawn(keep_running("event store", move || {
                    Arc::clone(&inner).store_events()
                }));
            }
            let inner = Arc::clone(self);
            tokio::spawn(keep_running("sender", move || {
                Arc::clone(&inner).send_due()
            }));
        });
    }

    fn queue(self: &Arc<Self>, event: Event) {
        self.ensure_started();
        let Ok(room) = Arc::clone(&self.room).try_acquire_owned() else {
            self.note_drop("too many events at once", &event);
            return;
        };
        self.queue_in(room, event);
    }

    fn queue_in(&self, room: OwnedSemaphorePermit, event: Event) {
        if let Err(e) = self.queue_tx.try_send(Queued { event, _room: room }) {
            self.note_drop("event queue closed", &e.into_inner().event);
        }
    }

    /// Queue an event of a sweep, which may wait for a place.
    async fn queue_patiently(self: &Arc<Self>, event: Event, patience: &mut Patience) {
        self.ensure_started();
        match self.sweep_place(patience).await {
            Some(place) => self.queue_in(place, event),
            None => self.queue(event),
        }
    }

    /// `None`: there is none, and no more time to wait for one.
    async fn sweep_place(&self, patience: &mut Patience) -> Option<OwnedSemaphorePermit> {
        if let Ok(place) = Arc::clone(&self.sweep_room).try_acquire_owned() {
            return Some(place);
        }
        if patience.left.is_zero() || self.stopping.has_begun() {
            return None;
        }
        let began = tokio::time::Instant::now();
        let place = tokio::select! {
            place = Arc::clone(&self.sweep_room).acquire_owned() => place.ok(),
            _ = self.stopping.begun() => None,
            _ = tokio::time::sleep(patience.left) => None,
        };
        patience.left = patience.left.saturating_sub(began.elapsed());
        place
    }

    fn note_drop(&self, reason: &str, event: &Event) {
        let (counter, kind) = match event.completion {
            None => (&self.dropped, "organization"),
            Some(_) => (&self.completions_dropped, "completion"),
        };
        let dropped = counter.fetch_add(1, Ordering::Relaxed) + 1;
        // Under overload this runs per event: warn on the first and every 100th.
        if dropped == 1 || dropped.is_multiple_of(100) {
            warn!(
                reason,
                kind,
                org_id = %event.organization_id,
                event = %event.name,
                dropped_total = dropped,
                "Outgoing webhook event dropped"
            );
        } else {
            debug!(
                reason,
                kind,
                org_id = %event.organization_id,
                event = %event.name,
                "Outgoing webhook event dropped"
            );
        }
    }

    async fn store_events(self: Arc<Self>) {
        loop {
            let queued = self.queue_rx.lock().await.recv().await;
            let Some(Queued { event, _room }) = queued else {
                return;
            };
            self.store_or_drop(&event).await;
        }
    }

    /// Store an event. A database that is away for a moment loses none; one that
    /// refuses the values never takes them.
    async fn store_or_drop(self: &Arc<Self>, event: &Event) {
        let mut waits = [200, 1_000, 5_000, 15_000].into_iter();
        loop {
            let stored = match self.pool.acquire().await {
                Ok(mut conn) => self.store(&mut conn, event).await,
                Err(e) => Err(e),
            };
            let Err(e) = stored else {
                self.wake.notify_one();
                return;
            };
            // Class 22: a value that cannot be stored. 23503: the organization or
            // the webhook is gone; the next try reads the webhooks again.
            let code = e
                .as_database_error()
                .and_then(|e| e.code())
                .unwrap_or_default();
            let gone = code == "23503" && event.completion.is_some();
            let wait = waits.next().filter(|_| !gone && !code.starts_with("22"));
            let Some(wait) = wait else {
                self.note_drop("could not be stored", event);
                warn!(error = %e, org_id = %event.organization_id, "Could not store an outgoing webhook event");
                return;
            };
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    }

    /// One waiting delivery for each webhook that wants the event.
    async fn store(&self, conn: &mut PgConnection, event: &Event) -> Result<(), sqlx::Error> {
        if let Some(target) = &event.completion {
            let stored = sqlx::query(
                r#"
                INSERT INTO outgoing_webhook_deliveries
                    (id, organization_id, url, secret, event, payload, status, attempts,
                     created_at, next_attempt_at)
                SELECT $1, $2, $3, $4, $5, $6, 'pending', 0, $7, NOW()
                WHERE NOT EXISTS (
                    SELECT 1 FROM outgoing_webhook_deliveries d
                    WHERE COALESCE(d.webhook_id, d.organization_id) = $2
                      AND d.next_attempt_at IS NOT NULL
                    OFFSET $8 LIMIT 1
                )
                ON CONFLICT (id) DO NOTHING
                RETURNING id
                "#,
            )
            .bind(event.id.to_string())
            .bind(&event.organization_id)
            .bind(&target.url)
            .bind(&target.secret)
            .bind(&event.name)
            .bind(event.envelope(event.id))
            .bind(event.created_at)
            .bind(MAX_WAITING_DELIVERIES - 1)
            .fetch_optional(conn)
            .await?;
            if stored.is_none() {
                self.note_drop("too many deliveries waiting", event);
            }
            return Ok(());
        }

        let webhooks: Vec<(String, bool)> = sqlx::query_as(
            r#"
            SELECT w.id, EXISTS (
                SELECT 1 FROM outgoing_webhook_deliveries d
                WHERE COALESCE(d.webhook_id, d.organization_id) = w.id
                  AND d.next_attempt_at IS NOT NULL
                OFFSET $3 LIMIT 1
            )
            FROM outgoing_webhooks w
            WHERE w.organization_id = $1 AND w.enabled AND $2 = ANY(w.events)
            "#,
        )
        .bind(&event.organization_id)
        .bind(&event.name)
        .bind(MAX_WAITING_DELIVERIES - 1)
        .fetch_all(&mut *conn)
        .await?;
        let (mut ids, mut webhook_ids, mut envelopes) = (Vec::new(), Vec::new(), Vec::new());
        for (webhook_id, full) in webhooks {
            if full {
                self.note_drop("too many deliveries waiting", event);
                continue;
            }
            let id = event.delivery_id(&webhook_id);
            ids.push(id.to_string());
            webhook_ids.push(webhook_id);
            envelopes.push(event.envelope(id));
        }
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query(
            r#"
            INSERT INTO outgoing_webhook_deliveries
                (id, webhook_id, event, payload, status, attempts, created_at, next_attempt_at)
            SELECT new.id, new.webhook_id, $4, new.payload, 'pending', 0, $5, NOW()
            FROM UNNEST($1::TEXT[], $2::TEXT[], $3::JSONB[]) AS new(id, webhook_id, payload)
            ON CONFLICT (id) DO NOTHING
            "#,
        )
        .bind(&ids)
        .bind(&webhook_ids)
        .bind(&envelopes)
        .bind(&event.name)
        .bind(event.created_at)
        .execute(conn)
        .await?;
        info!(
            event = %event.name,
            resource_id = %event.resource_id,
            org_id = %event.organization_id,
            count = ids.len(),
            "Webhook event stored for delivery"
        );
        Ok(())
    }

    /// Send what is due, for ever.
    async fn send_due(self: Arc<Self>) {
        let mut closed_unwanted: Option<Instant> = None;
        while !self.stopping.has_begun() {
            if closed_unwanted.is_none_or(|at| at.elapsed() >= CLOSE_UNWANTED_EVERY) {
                closed_unwanted = Some(Instant::now());
                if let Err(e) = sqlx::query(CLOSE_UNWANTED_SQL).execute(&self.pool).await {
                    warn!(error = %e, "Could not close unwanted webhook deliveries");
                }
            }

            // Every free slot, and at least one.
            let Ok(slot) = Arc::clone(&self.slots).acquire_owned().await else {
                return;
            };
            let mut slots = vec![slot];
            while let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() {
                slots.push(slot);
            }
            if self.stopping.has_begun() {
                return;
            }
            let taken = self.take_due(slots.len()).await.unwrap_or_else(|e| {
                warn!(error = %e, "Could not look for due webhook deliveries");
                Vec::new()
            });
            let more = taken.len() == slots.len();
            for (taken, slot) in taken.into_iter().zip(slots.drain(..)) {
                let request = InFlight::enter(Arc::clone(&self), &taken.lane, slot);
                let inner = Arc::clone(&self);
                tokio::spawn(async move {
                    let _request = request;
                    inner.deliver(&taken, false).await;
                });
            }
            drop(slots);
            if !more {
                let _ = tokio::time::timeout(LOOK_EVERY, self.wake.notified()).await;
            }
        }
    }

    async fn take_due(&self, limit: usize) -> Result<Vec<Taken>, sqlx::Error> {
        let (lanes, requests): (Vec<String>, Vec<i32>) = {
            let busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
            busy.iter().map(|(lane, n)| (lane.clone(), *n)).unzip()
        };
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        sqlx::query_as(TAKE_DUE_SQL)
            .bind(count(limit))
            .bind(lanes)
            .bind(requests)
            .bind(count(self.limits.per_webhook_concurrency))
            .fetch_all(&self.pool)
            .await
    }

    /// One attempt and its outcome. Returns whether it was delivered.
    async fn deliver(&self, taken: &Taken, manual: bool) -> bool {
        let outcome = self.send(taken).await;
        // An outcome that is not written means that the delivery is sent again
        // when the claim ends, so a short trouble is worth waiting for.
        for wait in [Some(200), Some(1_000), Some(5_000), None] {
            match self.record(taken, manual, &outcome).await {
                Ok(()) => break,
                Err(e) => warn!(
                    error = %e,
                    delivery_id = %taken.id,
                    "Failed to record webhook delivery attempt"
                ),
            }
            if let Some(wait) = wait {
                tokio::time::sleep(Duration::from_millis(wait)).await;
            }
        }
        outcome.delivered()
    }

    async fn send(&self, taken: &Taken) -> Outcome {
        let url = taken.url.as_deref().unwrap_or_default();
        if let Err(e) = check_url(url) {
            return Outcome::hopeless(e);
        }
        // The delivery log keeps the envelope; the webhook's format decides what
        // goes on the wire (the envelope itself for `json`). The signature covers
        // the bytes sent.
        let format = WebhookFormat::from_stored(taken.format.as_deref().unwrap_or_default());
        let body = body_for(format, &taken.envelope());
        let timestamp = Utc::now().timestamp();
        let mut request = self
            .client
            .post(url)
            .header("Content-Type", "application/json")
            .header("X-Spooled-Event", &taken.event)
            .header("X-Spooled-Timestamp", timestamp.to_string())
            .header("X-Spooled-Delivery-Attempt", taken.attempts.to_string());
        if taken.webhook_id.is_none() {
            request = request.header(reqwest::header::USER_AGENT, COMPLETION_WEBHOOK_USER_AGENT);
        }
        if let Some(secret) = taken.secret.as_deref().filter(|secret| !secret.is_empty()) {
            match sign_payload(secret, timestamp, &body) {
                Ok(signature) => request = request.header("X-Spooled-Signature", signature),
                Err(e) => return Outcome::hopeless(e.to_string()),
            }
        }
        match request.body(body).send().await {
            Ok(response) => {
                let status = response.status();
                Outcome {
                    status_code: Some(i32::from(status.as_u16())),
                    response_body: read_capped_body(response, MAX_STORED_RESPONSE_BODY_BYTES).await,
                    error: (!status.is_success()).then(|| format!("HTTP {}", status.as_u16())),
                    hopeless: false,
                }
            }
            Err(e) => Outcome::failed(describe_send_error(e)),
        }
    }

    async fn record(
        &self,
        taken: &Taken,
        manual: bool,
        outcome: &Outcome,
    ) -> Result<(), sqlx::Error> {
        let delivered = outcome.delivered();
        let made = taken.attempts - taken.manual_attempts;
        let retry_in = (!delivered && !outcome.hopeless && made < self.max_attempts)
            .then(|| f64::from(retry_delay_secs(made)));

        let Some(webhook_id) = &taken.webhook_id else {
            if let Some(secs) = retry_in {
                return self.plan_retry_of_completion(taken, secs, outcome).await;
            }
            if let Some(error) = &outcome.error {
                warn!(
                    org_id = %taken.lane,
                    event = %taken.event,
                    attempts = taken.attempts,
                    error,
                    "completion_webhook was not delivered"
                );
            }
            sqlx::query(
                "DELETE FROM outgoing_webhook_deliveries WHERE id = $1 AND retry_claim_token = $2",
            )
            .bind(&taken.id)
            .bind(taken.retry_claim_token)
            .execute(&self.pool)
            .await?;
            return Ok(());
        };

        let planned: Option<(Option<DateTime<Utc>>,)> = sqlx::query_as(
            r#"
            UPDATE outgoing_webhook_deliveries
            SET status = CASE WHEN $3 THEN 'success' ELSE 'failed' END,
                status_code = $4,
                response_body = $5,
                error = $6,
                delivered_at = CASE WHEN $3 THEN NOW() END,
                next_attempt_at = CASE
                    WHEN $3 OR $7 THEN NULL
                    WHEN $8 THEN next_attempt_at
                    ELSE NOW() + make_interval(secs => $9)
                END,
                retry_claimed_at = NULL
            WHERE id = $1 AND retry_claim_token = $2 AND status <> 'success'
            RETURNING next_attempt_at
            "#,
        )
        .bind(&taken.id)
        .bind(taken.retry_claim_token)
        .bind(delivered)
        .bind(outcome.status_code)
        .bind(&outcome.response_body)
        .bind(&outcome.error)
        .bind(outcome.hopeless)
        .bind(manual)
        .bind(retry_in)
        .fetch_optional(&self.pool)
        .await?;
        // None: another server took the delivery over, or it is deleted.
        let Some((planned,)) = planned else {
            return Ok(());
        };
        let given_up = !delivered && planned.is_none();
        if let Err(e) = self.note_health(webhook_id, outcome, given_up).await {
            // The delivery is settled; sending it again would not repair this.
            warn!(error = %e, webhook_id, "Failed to record webhook health");
        }
        Ok(())
    }

    async fn plan_retry_of_completion(
        &self,
        taken: &Taken,
        secs: f64,
        outcome: &Outcome,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE outgoing_webhook_deliveries \
             SET status = 'failed', status_code = $3, error = $4, retry_claimed_at = NULL, \
                 next_attempt_at = NOW() + make_interval(secs => $5) \
             WHERE id = $1 AND retry_claim_token = $2",
        )
        .bind(&taken.id)
        .bind(taken.retry_claim_token)
        .bind(outcome.status_code)
        .bind(&outcome.error)
        .bind(secs)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Keep the webhook's own columns current, and switch it off when it has been
    /// dead for long enough.
    ///
    /// `failure_count` counts deliveries that were given up, not attempts, and any
    /// success ends the streak.
    async fn note_health(
        &self,
        webhook_id: &str,
        outcome: &Outcome,
        given_up: bool,
    ) -> Result<(), sqlx::Error> {
        // The mark of a webhook that was switched off stays while it is off: a
        // manual retry of an old delivery does not switch it on.
        let mut tx = self.pool.begin().await?;
        let failures: Option<i32> = sqlx::query_scalar(
            r#"
            UPDATE outgoing_webhooks
            SET last_triggered_at = NOW(),
                failure_count = CASE WHEN $2 THEN 0 ELSE failure_count + $3 END,
                last_status = CASE
                    WHEN last_status = $4 AND NOT enabled THEN last_status
                    WHEN $2 THEN 'success'
                    ELSE 'failed'
                END,
                updated_at = NOW()
            WHERE id = $1
            RETURNING failure_count
            "#,
        )
        .bind(webhook_id)
        .bind(outcome.delivered())
        .bind(i32::from(given_up))
        .bind(AUTO_DISABLED_STATUS)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(failures) = failures else {
            return Ok(());
        };
        if outcome.delivered() {
            sqlx::query(
                "UPDATE outgoing_webhook_health SET failing_since = NULL \
                 WHERE webhook_id = $1 AND failing_since IS NOT NULL",
            )
            .bind(webhook_id)
            .execute(&mut *tx)
            .await?;
        }
        if !given_up {
            return tx.commit().await;
        }

        // The first failure starts the streak, whatever is stored: 0.1.133 does not
        // know this table, and ends a streak without a trace here.
        let long_enough: bool = sqlx::query_scalar(
            r#"
            INSERT INTO outgoing_webhook_health AS h (webhook_id, failing_since)
            VALUES ($1, NOW())
            ON CONFLICT (webhook_id) DO UPDATE
            SET failing_since = CASE WHEN $2 THEN NOW() ELSE COALESCE(h.failing_since, NOW()) END
            RETURNING failing_since <= NOW() - make_interval(hours => $3)
            "#,
        )
        .bind(webhook_id)
        .bind(failures == 1)
        .bind(AUTO_DISABLE_HOURS)
        .fetch_one(&mut *tx)
        .await?;
        // Its name and organization, from the one statement that switches it off.
        let mut switched_off: Option<(String, String)> = None;
        if long_enough && failures >= AUTO_DISABLE_FAILURE_THRESHOLD {
            switched_off = sqlx::query_as(
                "UPDATE outgoing_webhooks SET enabled = FALSE, last_status = $2 \
                 WHERE id = $1 AND enabled RETURNING name, organization_id",
            )
            .bind(webhook_id)
            .bind(AUTO_DISABLED_STATUS)
            .fetch_optional(&mut *tx)
            .await?;
        }
        if switched_off.is_some() {
            sqlx::query(
                r#"
                UPDATE outgoing_webhook_health
                SET disabled_reason = format(
                        '%s deliveries in a row have failed since %s UTC. Last error: %s',
                        $2::INT,
                        to_char(failing_since AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI'),
                        $3::TEXT
                    )
                WHERE webhook_id = $1
                "#,
            )
            .bind(webhook_id)
            .bind(failures)
            .bind(outcome.error.as_deref().unwrap_or_default())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        if let Some((name, org_id)) = switched_off {
            error!(
                webhook_id,
                failures, "Outgoing webhook switched off: its deliveries have failed for a day"
            );
            self.tell_switched_off(&name, &org_id).await;
        }
        Ok(())
    }

    /// One mail to the login address of the organization, if it has one.
    async fn tell_switched_off(&self, webhook: &str, org_id: &str) {
        let Some(settings) = self.mail.get() else {
            return;
        };
        let address: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(
            "SELECT billing_email FROM organizations \
             WHERE id = $1 AND billing_email IS NOT NULL \
               AND billing_email_verified_at IS NOT NULL AND plan_tier <> 'deleted'",
        )
        .bind(org_id)
        .fetch_optional(&self.pool)
        .await;
        match address {
            Ok(Some(address)) => crate::mailer::notify(
                settings,
                &address,
                "A Spooled Cloud webhook was switched off",
                vec![
                    format!(
                        "Your webhook \"{webhook}\" was switched off, because its deliveries \
                         have failed for more than a day. No events are sent to it any more."
                    ),
                    "The last error is shown with the webhook in the dashboard. Once its endpoint \
                     works again, enable the webhook there or with the API."
                        .to_string(),
                ],
            ),
            Ok(None) => {}
            Err(e) => warn!(error = %e, "Could not read whom to tell about a webhook"),
        }
    }
}

/// A request in flight: its slot, and its place in the lane.
struct InFlight {
    inner: Arc<Inner>,
    lane: String,
    slot: Option<OwnedSemaphorePermit>,
}

impl InFlight {
    fn enter(inner: Arc<Inner>, lane: &str, slot: OwnedSemaphorePermit) -> Self {
        let mut busy = inner.busy.lock().unwrap_or_else(|e| e.into_inner());
        *busy.entry(lane.to_string()).or_insert(0) += 1;
        drop(busy);
        Self {
            inner,
            lane: lane.to_string(),
            slot: Some(slot),
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut busy = self.inner.busy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(requests) = busy.get_mut(&self.lane) {
            *requests -= 1;
            if *requests <= 0 {
                busy.remove(&self.lane);
            }
        }
        drop(busy);
        self.slot = None;
        self.inner.wake.notify_one();
    }
}

/// Run `task` again when it panics. What it had in hand is lost, or due again when
/// its claim ends.
async fn keep_running<F, T>(name: &'static str, task: F)
where
    F: Fn() -> T,
    T: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        match tokio::spawn(task()).await {
            Err(e) if e.is_panic() => {
                error!(task = name, "Outgoing webhook task panicked; restarting it");
                tokio::time::sleep(LOOK_EVERY).await;
            }
            _ => return,
        }
    }
}

/// Refuse a URL that the policy against requests to internal addresses forbids.
///
/// Scheme, hostname and literal addresses only: the check of a name's addresses
/// blocks, and this runs on the async runtime for every attempt. The resolver
/// inside the HTTP client (`security::http_client`) checks the address that is
/// really connected to. Creating, updating and testing a webhook resolve the name
/// too, where the user sees the error.
fn check_url(url: &str) -> Result<(), String> {
    let options = UrlValidationOptions {
        check_dns_resolution: false,
        ..UrlValidationOptions::default()
    };
    validate_url_ssrf(url, &options).map_err(|e| {
        warn!(url = %url, error = %e, "Webhook URL validation failed (SSRF protection)");
        format!("Invalid webhook URL: {e}")
    })
}

/// Read at most `limit` bytes of a response as text. Reading to the end of a
/// short body also lets the connection go back to the pool. `None` if empty.
async fn read_capped_body(mut response: reqwest::Response, limit: usize) -> Option<String> {
    let mut buf = Vec::new();
    while buf.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let take = chunk.len().min(limit - buf.len());
                buf.extend_from_slice(&chunk[..take]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    let mut text = String::from_utf8_lossy(&buf).replace('\0', "");
    // A character cut at the limit decodes to U+FFFD, which is wider.
    while text.len() > limit {
        text.pop();
    }
    (!text.is_empty()).then_some(text)
}

/// A send error with its causes: reqwest's own message ("error sending
/// request") says little, the chain has the useful part ("connection
/// refused", "operation timed out"). The URL is left out; the user has it.
fn describe_send_error(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.ends_with(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// Postgres TEXT cannot hold NUL; keep at most `max_chars` characters.
fn clean_text(text: String, max_chars: usize) -> String {
    let mut text = text.replace('\0', "");
    if let Some((cut, _)) = text.char_indices().nth(max_chars) {
        text.truncate(cut);
    }
    text
}

/// `X-Spooled-Signature`: HMAC-SHA256 of `{timestamp}.{body}`.
pub(crate) fn sign_payload(secret: &str, timestamp: i64, payload_json: &str) -> Result<String> {
    type HmacSha256 = Hmac<Sha256>;
    let message = format!("{}.{}", timestamp, payload_json);
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).context("HMAC can take key of any size")?;
    mac.update(message.as_bytes());
    Ok(format!(
        "sha256={}",
        hex::encode(mac.finalize().into_bytes())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_payload_matches_org_webhook_format() {
        let sig = sign_payload("whsec_test", 1_700_000_000, r#"{"event":"job.completed"}"#)
            .expect("sign");
        assert!(sig.starts_with("sha256="));
        assert_eq!(sig.len(), "sha256=".len() + 64);
        let again = sign_payload("whsec_test", 1_700_000_000, r#"{"event":"job.completed"}"#)
            .expect("sign again");
        assert_eq!(sig, again);
    }

    #[test]
    fn delivery_limits_give_one_webhook_a_quarter() {
        let limits = |max_concurrent, queue_capacity, per_webhook_concurrency| DeliveryLimits {
            max_concurrent,
            queue_capacity,
            per_webhook_concurrency,
        };
        assert_eq!(DeliveryLimits::from_concurrency(64), limits(64, 1024, 16));
        assert_eq!(DeliveryLimits::from_concurrency(0), limits(1, 16, 1));
        assert_eq!(
            DeliveryLimits::from_concurrency(usize::MAX).max_concurrent,
            MAX_SENDERS
        );
        assert_eq!(limits(2, 0, 9).normalized(), limits(2, 1, 2));
    }

    /// A service with 4 places for requests and 1 for sweeps, whose database never
    /// answers: an event keeps its place for minutes. With a paused clock.
    fn without_database() -> OutgoingWebhookService {
        let pool = PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
        let limits = DeliveryLimits {
            max_concurrent: 1,
            queue_capacity: 4,
            per_webhook_concurrency: 1,
        };
        OutgoingWebhookService::with_limits(pool, 1, limits)
    }

    fn cancel_jobs(service: &OutgoingWebhookService, org_id: &str, jobs: usize) {
        for n in 0..jobs {
            service.spawn_dispatch(
                org_id.into(),
                "job.cancelled".into(),
                n.to_string(),
                json!({}),
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_sweep_waits_once_for_all_its_events_and_then_drops() {
        let service = without_database();
        let mut patience = Patience::default();
        let began = tokio::time::Instant::now();
        for _ in 0..2 {
            let sweep = service.holding();
            cancel_jobs(&sweep, "o", 10);
            sweep.queue_held(&mut patience).await;
        }
        let waited = began.elapsed();
        assert!(
            waited >= SWEEP_PATIENCE && waited < SWEEP_PATIENCE + Duration::from_secs(1),
            "{waited:?}"
        );
        // One place of the sweeps, and then the four of everybody.
        assert_eq!(service.deliveries_queued(), 5);
        assert_eq!(service.deliveries_dropped(), 15);
    }

    #[tokio::test(start_paused = true)]
    async fn a_sweep_that_waits_takes_no_place_from_a_request() {
        let service = without_database();
        let sweep = service.holding();
        cancel_jobs(&sweep, "large", 1_000);
        let waiting = tokio::spawn(async move {
            sweep.queue_held(&mut Patience::default()).await;
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel_jobs(&service, "small", 4);
        assert_eq!(service.deliveries_dropped(), 0);
        assert_eq!(service.deliveries_queued(), 5);
        assert!(!waiting.is_finished());
        waiting.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_server_ends_the_waiting() {
        let service = without_database();
        let sweep = service.holding();
        cancel_jobs(&sweep, "o", 10);
        let began = tokio::time::Instant::now();
        sweep.spawn_queue_held();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(service.deliveries_queued(), 1, "the others wait");
        service.stop_sending();
        // The end of the process waits for the task as well.
        service.inner.stopping.released().await;
        assert!(began.elapsed() < Duration::from_secs(2));
        assert_eq!(service.deliveries_queued(), 5);
        assert_eq!(service.deliveries_dropped(), 5);
    }

    #[test]
    fn organizations_take_turns_in_a_sweep() {
        let event = |org: &str, job: &str| {
            Event::new(org.into(), "job.cancelled".into(), job.into(), json!({}))
        };
        let events = vec![
            event("a", "1"),
            event("a", "2"),
            event("a", "3"),
            event("b", "4"),
        ];
        let order: Vec<String> = take_turns(events)
            .into_iter()
            .map(|event| event.resource_id)
            .collect();
        assert_eq!(order, ["1", "4", "2", "3"]);
    }

    #[test]
    fn five_attempts_take_about_half_an_hour() {
        let waits: Vec<u32> = (1..=4).map(retry_delay_secs).collect();
        assert_eq!(waits, [10, 60, 300, 1500]);
        assert_eq!(waits.iter().sum::<u32>(), 31 * 60 + 10);
        assert_eq!(retry_delay_secs(5), 3600);
        assert_eq!(retry_delay_secs(i32::MAX), 3600);
    }

    #[test]
    fn an_event_that_is_stored_twice_keeps_its_delivery_ids() {
        let event = Event::new("o".into(), "job.created".into(), "j".into(), json!({}));
        let id = event.delivery_id("hook-1");
        assert_eq!(id, event.delivery_id("hook-1"));
        assert_ne!(id, event.delivery_id("hook-2"));
        assert_eq!(id.get_version_num(), 4);
        assert_eq!(event.envelope(id)["id"], id.to_string());
        let again = Event::new("o".into(), "job.created".into(), "j".into(), json!({}));
        assert_ne!(id, again.delivery_id("hook-1"));
    }

    #[test]
    fn clean_text_strips_nul_and_cuts_on_a_char_boundary() {
        assert_eq!(clean_text("a\0b".to_string(), 10), "ab");
        assert_eq!(clean_text("żółw".to_string(), 2), "żó");
        assert_eq!(clean_text("ok".to_string(), 10), "ok");
    }

    #[test]
    fn sign_payload_changes_with_secret_or_body() {
        let a = sign_payload("a", 1, "{}").unwrap();
        let b = sign_payload("b", 1, "{}").unwrap();
        let c = sign_payload("a", 1, "{\"x\":1}").unwrap();
        assert_ne!(a, b);
        assert_ne!(a, c);
    }
}
