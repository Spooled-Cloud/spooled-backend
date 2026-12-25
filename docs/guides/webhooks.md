# Webhooks Guide

Complete guide to receiving and sending webhooks with Spooled Cloud.

## Table of Contents

1. [Overview](#overview)
2. [Incoming Webhooks](#incoming-webhooks)
3. [Custom Webhooks](#custom-webhooks)
4. [Signature Verification](#signature-verification)
5. [Outgoing Webhooks](#outgoing-webhooks)
6. [Best Practices](#best-practices)

---

## Overview

Spooled supports webhooks in two directions:

1. **Incoming webhooks** — Receive events from any external service and automatically create jobs
2. **Outgoing webhooks** — Send notifications when jobs complete, fail, or hit DLQ

---

## Incoming Webhooks

### How It Works

```
┌──────────┐     ┌─────────────┐     ┌─────────┐     ┌──────────┐
│ External │────▶│   Spooled   │────▶│ Verify  │────▶│  Create  │
│  Source  │     │  Endpoint   │     │Signature│     │   Job    │
└──────────┘     └─────────────┘     └─────────┘     └──────────┘
```

### Supported Incoming Webhooks

Spooled currently supports **one** incoming webhook endpoint per organization:

| Type | Endpoint | Authentication |
|------|----------|----------------|
| Custom | `/api/v1/webhooks/{org_id}/custom` | `X-Webhook-Token` (required) |

Incoming custom webhooks **always require** the `X-Webhook-Token` header.
Tokens are generated automatically when your organization is created.

---

## Custom Webhooks

For any external service, use the custom webhook endpoint.

### Get Your Webhook URL

```bash
curl https://api.spooled.cloud/api/v1/organizations/webhook-token \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

Response:

```json
{
  "webhook_url": "https://api.spooled.cloud/api/v1/webhooks/org_abc123/custom",
  "webhook_token": "whk_xxxxxxxxxxxx"
}
```

The server makes the token, and `POST /organizations/webhook-token/regenerate` replaces it. A
`webhook_token` in the `settings` of `PUT /organizations/{id}` is ignored, so settings that were read
before a rotation can be written back without bringing the old token back.

### Send Webhooks to Spooled

```bash
curl -X POST https://api.spooled.cloud/api/v1/webhooks/org_abc123/custom \
  -H "X-Webhook-Token: whk_xxxxxxxxxxxx" \
  -H "Content-Type: application/json" \
  -d '{
    "queue_name": "my-events",
    "event_type": "order.created",
    "payload": {
      "order_id": 12345,
      "customer": "John Doe",
      "total": 99.99
    },
    "priority": 0,
    "idempotency_key": "order-12345"
  }'
```

Response:

```json
{
  "job_id": "job_550e8400e29b41d4",
  "queue_name": "my-events",
  "status": "pending"
}
```

### Request Fields

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `queue_name` | string | Yes | Target queue (1-100 chars: letters, digits, `-`, `_`, `.`; the names a worker can claim) |
| `payload` | object | Yes | Job data (request body is capped at 2 MiB; the plan's job payload cap also applies; a string or object key containing U+0000 is a `400`, as on `POST /jobs`) |
| `event_type` | string | No | Event type for logging |
| `priority` | integer | No | -100 to 100 (default: 0) |
| `idempotency_key` | string | No | Prevent duplicates (an empty or whitespace-only value is no key: each delivery creates its own job) |

### Managing Webhook Token

```bash
# Regenerate token (invalidates old one)
curl -X POST https://api.spooled.cloud/api/v1/organizations/webhook-token/regenerate \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

### Inbound Request Log

`GET /api/v1/webhooks/deliveries` lists the requests this endpoint accepted for your
organization, newest first, so you can check that a provider is calling and what became of each
call. It is the log of INBOUND requests only, so it is empty for an organization that just sends
webhooks; the deliveries Spooled makes to your own URLs are listed per webhook at
`GET /api/v1/outgoing-webhooks/{id}/deliveries` (see [Delivery History](#delivery-history)):

```bash
curl "https://api.spooled.cloud/api/v1/webhooks/deliveries?status=duplicate&limit=20" \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

```json
[
  {
    "id": "d3a1c0f2-...",
    "provider": "custom",
    "event_type": "order.created",
    "matched_queue": "my-events",
    "job_id": "job_550e8400e29b41d4",
    "status": "created",
    "created_at": "2026-10-12T09:15:00Z"
  }
]
```

`status` is `created` when the request made a new job and `duplicate` when its `idempotency_key`
matched an existing one (`job_id` and `matched_queue` then name that job and its queue). Filters:
`status`, `since` (RFC 3339), `queue_name` (alias `queue`), `limit` (default 50, at most 100) and
`offset`; the `X-Has-More` response header (`true` or `false`, since 0.1.124) says whether another
page follows. Only accepted requests are logged: a wrong token or an over-limit request writes
nothing. The log never returns the payload, a signature or the token, it needs an unrestricted API
key (a queue-scoped key gets `403`), and entries older than 0.1.122 have a `null` `job_id` and
`status`. Entries are removed with the rest of your delivery history (see the retention table
under [Delivery History](#delivery-history)).

---

## Signature Verification

### Custom Webhook Token

For custom webhooks, we use a simple token-based authentication:

```python
def verify_webhook_token(request) -> bool:
    token = request.headers.get('X-Webhook-Token')
    return token == os.environ['WEBHOOK_TOKEN']
```

---

## Outgoing Webhooks

### Completion Webhooks

Get notified when a specific job completes:

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -d '{
    "queue_name": "exports",
    "payload": {"user_id": 123},
    "completion_webhook": "https://api.example.com/webhooks/export-complete",
    "completion_webhook_secret": "whsec_optional_shared_secret"
  }'
```

When job completes, Spooled POSTs to your URL. With `completion_webhook_secret` set, also sends
`X-Spooled-Timestamp` and `X-Spooled-Signature` (`sha256=` HMAC of `{timestamp}.{rawBody}`), same as org outgoing webhooks. Without a secret, the callback is unsigned.

```json
{
  "id": "dlv_xxx",
  "event": "job.completed",
  "created_at": "2024-01-15T10:30:00Z",
  "data": {
    "job_id": "job_xxx",
    "queue_name": "exports",
    "status": "completed",
    "result": { ... }
  }
}
```

`id` is the delivery id included in the signed bytes. A failed or dead-lettered job uses event
`job.failed` and `data.error` (a string) instead of `data.result`. There is no `data.completed_at`.

A completion webhook is stored and repeated like the organization's webhooks: up to five attempts in
about half an hour, at least once, always with the same `id` (see [Retry Behavior](#retry-behavior)).
It has no delivery history and cannot be retried by hand. The jobs of one organization get at most a
quarter of the requests that may be in flight, so one slow callback URL does not hold up other
organizations. With 10,000 callbacks of an organization waiting, further ones are dropped (counted in
`spooled_completion_webhooks_dropped_total` on a self-hosted deployment).
A job that is dead-lettered also sends its completion webhook, with event
`job.failed` and `data.status` `deadletter`, however it got there (a failure the worker reported,
a lease that expired on the last retry, or a worker that went offline).

### Event Subscriptions

Subscribe to events for all jobs:

```bash
curl -X POST https://api.spooled.cloud/api/v1/outgoing-webhooks \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -d '{
    "name": "Job Notifications",
    "url": "https://api.example.com/webhooks/spooled",
    "events": ["job.completed", "job.failed", "worker.registered"],
    "secret": "your_webhook_secret"
  }'
```

### Chat Formats (Slack, Discord, Teams)

By default a webhook receives the signed JSON event envelope (see
[Outgoing Webhook Format](#outgoing-webhook-format)). Set `format` to send a short chat message
instead, so the incoming-webhook URL of the chat service can be used as it is:

```bash
curl -X POST https://api.spooled.cloud/api/v1/outgoing-webhooks \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -d '{
    "name": "Slack alerts",
    "url": "https://hooks.slack.com/services/T000/B000/XXXX",
    "events": ["job.failed", "workflow.failed"],
    "format": "slack"
  }'
```

| `format` | Body sent | Notes |
|----------|-----------|-------|
| `json` (default) | `{id, event, created_at, data}` | The signed envelope, unchanged. Every webhook created before 0.1.122 is `json` |
| `slack` | `{"text": "..."}` | mrkdwn; `&`, `<` and `>` in values are escaped, so a value cannot become a link or an `<!channel>` |
| `discord` | `{"content": "...", "allowed_mentions": {"parse": []}}` | At most 2,000 characters, markdown escaped; `allowed_mentions` is empty, so an `@everyone` in an error text pings nobody |
| `teams` | A `MessageCard` (`title`, `summary`, `themeColor`, `text`, one section of `facts`) | The legacy Office 365 connector card. **Teams Workflows (Power Automate) webhooks expect an Adaptive Card and reject it** |

The message has a title for the event ("Spooled: job failed") and these fields of the event's
`data`, in this order, when present: name, workflow, job, queue, schedule, worker, host, status,
previous status, source, completed / failed / total jobs, error, reason and message. A value is
cut at 300 characters.

- `format` is case-insensitive when you send it; anything but the four values is a `400`. On
  `PUT /api/v1/outgoing-webhooks/{id}`, omitting it keeps the current format.
- The headers are the same for every format and `X-Spooled-Signature` (when a secret is set)
  signs the bytes actually sent. Chat services ignore it, so a `secret` is rarely worth setting
  for them.
- The message is built when the delivery is sent. The delivery history keeps the JSON envelope in
  `payload`, and a manual retry sends with the webhook's current format.
- `POST /api/v1/outgoing-webhooks/{id}/test` sends the test in the chat format as well; Slack and
  Discord answer `400` to raw JSON.

### Updating a Webhook

`PUT /api/v1/outgoing-webhooks/{id}` is a partial update: fields you omit keep their
current value.

```bash
# Rotate the signing secret
curl -X PUT https://api.spooled.cloud/api/v1/outgoing-webhooks/{id} \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -d '{"secret": "your_new_webhook_secret"}'
```

The `secret` field has three states:

| You send | Result |
|----------|--------|
| Field omitted | Current secret is kept |
| `"secret": "new_value"` | Secret is replaced |
| `"secret": null` | Secret is **removed** |

> **⚠️ Sending `"secret": null` deletes the secret.** Deliveries then go out unsigned,
> with no `X-Spooled-Signature` header at all, and any receiver that enforces signature
> verification will reject every one of them. This is how you deliberately remove a
> secret. It is also a trap for clients that round-trip the whole object and serialise
> unchanged fields as explicit `null` — send only the fields you mean to change, or set
> the secret to a string rather than `null`.

### Delivery History

You can inspect deliveries and retry individual delivery attempts:

```bash
# List delivery history
curl https://api.spooled.cloud/api/v1/outgoing-webhooks/{id}/deliveries \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"

# Retry a specific delivery (max 10 total attempts per delivery)
curl -X POST https://api.spooled.cloud/api/v1/outgoing-webhooks/{id}/retry/{delivery_id} \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

> **Note:** You cannot retry successful deliveries, and each delivery has a maximum of 10 total delivery attempts across automatic and manual retries.
> A manual retry sends at once, also while the next automatic attempt is still waiting. If it fails, the
> planned attempts stay as they were. While an attempt of the same delivery is on its way (or after a
> second click) the answer is `409` ("A retry of this delivery is already in progress") and nothing is sent.

`status` is `pending` until the first attempt has ended, then `success` or `failed`. `next_attempt_at` is
when Spooled sends a delivery (again) by itself; when it is `null`, no attempt is planned. A `failed`
delivery with a `next_attempt_at` is not lost yet. `delivered_at` is set by a success only.

Each delivery record explains a failure: `error` holds the reason (`HTTP 503`, a transport error such
as a refused connection or a timeout, or `Invalid webhook URL: ...`), `response_body` the first 1 KiB
of your endpoint's answer (for any status), and `status_code` is `null` when no response arrived at
all. Manually retrying a delivery whose stored URL is rejected by the SSRF check answers
`{"success": false}` and counts as a failed delivery.

Delivery history is kept for your plan's history retention window, then removed:

| Plan | Delivery history kept |
|------|----------------------|
| Free | 1 day |
| Starter | 7 days |
| Pro | 30 days |
| Enterprise | 90 days |

Once a delivery row is swept it disappears from the list and can no longer be retried,
so on Free you are debugging today's failures, not last week's. Only the newest 100
deliveries per webhook are returned in any case — export anything you need to keep.

### Event Types

| Event | Description |
|-------|-------------|
| `job.created` | New job enqueued |
| `job.started` | Job claimed by worker |
| `job.completed` | Job completed successfully |
| `job.failed` | Job failed; `data.status` may be `failed` or `deadletter`. A job dead-lettered because its lease expired or its worker went offline sends it too (`data.status` `deadletter`, `data.error` the reason) |
| `job.cancelled` | Job cancelled: by a request, with its workflow, or by the server because a job it waited for cannot complete any more. `data.old_status` is the status it left; `data.reason` is absent for a single cancel, else `workflow_cancelled`, `parent_failed`, `dependency_failed`, `parent_expired`, `dependency_expired` or `dependency_deleted` |
| `job.deadlettered` | Job moved to the dead-letter queue. Sent next to every `job.failed` whose `data.status` is `deadletter`, with the same `data` |
| `job.retried` | A `failed`, `deadletter` or `cancelled` job put back to `pending` by `POST /api/v1/jobs/{id}/retry`, `POST /api/v1/jobs/dlq/retry` or `POST /api/v1/workflows/{id}/retry`; `data.old_status` is the status it left, `data.source` the endpoint (`job_retry`, `dlq_retry`, `workflow_retry`) |
| `workflow.completed` | Workflow finished with no failed or dead-lettered job. See below |
| `workflow.failed` | Workflow finished with at least one failed or dead-lettered job. See below |
| `workflow.cancelled` | Workflow cancelled: by a request, or because one of its jobs was cancelled and none failed. Its waiting jobs send `job.cancelled` too. See below |
| `queue.paused` | Queue paused |
| `queue.resumed` | Queue resumed |
| `worker.registered` | New worker connected |
| `worker.deregistered` | Worker disconnected |
| `schedule.triggered` | Schedule created jobs |

#### When workflow outcomes are announced

`workflow.completed`, `workflow.failed` and `workflow.cancelled` are not sent by the request that cancels
the workflow or settles its last job. A scheduler pass, every 10 seconds, announces the workflows that ended since the last one, and stores
the deliveries together with the mark that the outcome was announced. So:

- **Each outcome is announced once,** also with several Spooled instances and over a restart. Its
  delivery is repeated like any other (see [Retry Behavior](#retry-behavior)).
- **A pass sees only the workflow's state at that moment.** A failed workflow that is retried
  with `POST /api/v1/workflows/{id}/retry` before the next pass, so within about 10 seconds of
  failing, never announces that `workflow.failed`; the outcome it reaches after the retry is
  announced.
- **Only outcomes less than an hour old are sent.** An outcome reached while no scheduler ran
  for over an hour is never sent.

If you act on workflow outcomes, treat the event as a prompt and confirm with
`GET /api/v1/workflows/{id}`.

#### Data of the newer events

Every event uses the envelope below; only `data` differs.

```json
// job.deadlettered: the data of the job.failed it follows
{"job_id": "job_xxx", "queue_name": "emails", "status": "deadletter", "error": "Failed after 3 retries"}

// job.retried
{"job_id": "job_xxx", "queue_name": "emails", "status": "pending", "old_status": "deadletter",
 "source": "dlq_retry", "workflow_id": "wf_xxx"}

// workflow.completed / workflow.failed / workflow.cancelled
{"workflow_id": "wf_xxx", "name": "nightly-export", "status": "failed", "total_jobs": 5,
 "completed_jobs": 3, "failed_jobs": 2, "created_at": "2026-10-12T00:00:00Z",
 "started_at": "2026-10-12T00:00:12Z", "completed_at": "2026-10-12T00:03:40Z",
 "metadata": null}
```

- `job.deadlettered` is sent once per dead-lettering, whichever path did it (a failure the worker
  reported over REST or gRPC, a lease that expired on the last retry, a worker that went offline,
  a job too large for a gRPC message), right after the matching `job.failed`. Subscribe to only
  one of the two unless you want both.
- `job.retried`: `old_status` is `failed`, `deadletter` or `cancelled` (a dependent that comes back
  with the job it waits for; its `status` is `scheduled` when it is planned for later); `source` is `job_retry`, `dlq_retry` or `workflow_retry`; `workflow_id` is present
  only for a workflow job. One event per job, sent after the retry committed.
- `workflow_id` in the `workflow.*` events is the id to pass to
  `GET /api/v1/workflows/{id}`.

### Outgoing Webhook Format

```json
{
  "id": "evt_xxx",
  "event": "job.completed",
  "created_at": "2024-01-15T10:30:00Z",
  "data": {
    "job_id": "job_xxx",
    "queue_name": "emails",
    "status": "completed",
    "result": { ... }
  }
}
```

### Webhook Headers

Outgoing webhooks include:

```
Content-Type: application/json
X-Spooled-Event: job.completed
X-Spooled-Signature: sha256=xxxxx
X-Spooled-Timestamp: 1705315800
X-Spooled-Delivery-Attempt: 1
```

The delivery ID is the top-level `id` field in the JSON body. It is the same on every attempt, so use it
to recognize a delivery you have already handled. With a chat `format` the body is
the chat message, which has no `id`; read the delivery ID from the delivery history instead.

### Verify Outgoing Webhook Signature

```python
import hmac
import hashlib

def verify_spooled_signature(payload: bytes, signature: str, timestamp: str, secret: str) -> bool:
    signed_payload = f"{timestamp}.{payload.decode()}"
    expected = hmac.new(
        secret.encode(),
        signed_payload.encode(),
        hashlib.sha256
    ).hexdigest()
    
    return hmac.compare_digest(f"sha256={expected}", signature)
```

### Retry Behavior

A delivery is stored in the database before it is sent, and sent until your URL accepts it or five
attempts have failed:

| Attempt | Sent |
|---------|------|
| 1 | At once |
| 2 | 10 seconds after the first has failed |
| 3 | 1 minute later |
| 4 | 5 minutes later |
| 5 | 25 minutes later |

- **A restart or a deploy of Spooled loses no stored delivery.** The next server goes on where the last
  one stopped.
- **Delivery is at least once, so the same delivery can arrive twice:** when your answer is lost on its way, or a
  server stops before it has noted your answer. The `id` in the body stays the same on every attempt.
- An event is stored a moment after the change it reports. Only a server that is killed in that moment, or
  that cannot store it because of a longer outage of the database or too many events at once, loses it.
  When Spooled itself changes many jobs at once (it cancels the jobs that wait for a failed or deleted one,
  or dead-letters the jobs of a lost worker), their events wait up to 15 seconds for their turn to be stored.
  Reconcile with the API where a missing event would hurt.

Five attempts is the default; on a self-hosted deployment the limit is `OUTGOING_WEBHOOK_MAX_ATTEMPTS`
(attempts beyond the fifth follow an hour apart). After the last one the delivery stays `failed`, and you
can send it again with the manual retry endpoint above.

A delivery is successful only when your URL itself answers 2xx. **Redirects are not followed**
(organization webhooks, `POST /outgoing-webhooks/{id}/test` and per-job completion callbacks): a
`301`, `302`, `303`, `307` or `308` is a failed attempt, stored with that status code and the error
`HTTP 302`, and it is retried like any other non-2xx answer. A redirected POST would reach the new
address as a GET with no body, or, for `307` and `308`, would send the signed body and headers to
a host you did not configure, so set the webhook URL to the final address (including a trailing
slash if your server redirects without one).

One webhook may have at most a quarter of the requests in flight
(`OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES`, default 64 per server, so 16), and webhooks take turns, so a
slow endpoint cannot hold up others. A delivery that waits for a retry holds no place. Every attempt uses
the webhook's current URL, secret and format. When the webhook is disabled, or no longer subscribes to the
event, its waiting deliveries are closed as `failed`; you can retry them by hand. Deleting a webhook deletes
its deliveries.

With 10,000 deliveries of one webhook waiting, further events are **not stored for it**. On a self-hosted
deployment `spooled_outgoing_webhook_deliveries_dropped_total` counts them (see the operations guide).
Raise `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES` if a busy, healthy endpoint needs more than a quarter of
the requests. Delivery order is not guaranteed — use the event `created_at` if you need ordering.

### Automatic Disabling

**When at least 20 deliveries in a row have failed over at least 24 hours, Spooled disables the webhook.** An
outage of minutes or hours does not. The webhook is then set to `enabled: false` with
`last_status: "auto_disabled"`, and `disabled_reason` says since when it failed and with what error. It
receives no events until you switch it on again. The confirmed billing email of the organization gets one
mail about it, if the server has a mail provider.

`last_status` is `success` or `failed` (the last attempt), or `auto_disabled`. Poll the webhook, or watch
for `failure_count` climbing, to notice early:

```bash
curl https://api.spooled.cloud/api/v1/outgoing-webhooks/{id} \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

`failure_count` counts **consecutive failed deliveries**: those that were given up after their last attempt,
not single attempts. Any successful delivery, including a successful manual retry, resets it to 0.

A stored URL that the SSRF check rejects (a private address or an internal hostname) is a failed
delivery without retries. A hostname that resolves to a private address is an ordinary failed attempt and
is repeated. Both count towards the 20.

To turn the webhook back on once your endpoint is healthy:

```bash
curl -X PUT https://api.spooled.cloud/api/v1/outgoing-webhooks/{id} \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -d '{"enabled": true}'
```

Turning a webhook back on, or changing its `url`, starts a fresh failure count (`failure_count`
back to 0) and clears `disabled_reason`, so the first failed delivery after you fix the endpoint does not
disable it again.

> **Note:** Re-enabling counts against your plan's webhook limit. If you created other
> webhooks while this one was disabled you may already be at the cap, and the request
> returns `429` with `QUOTA_EXCEEDED` — delete or disable another webhook first.

---

## Best Practices

### 1. Always Verify Signatures

Never process webhooks without verifying the signature:

```python
@app.post("/webhooks/spooled")
def handle_webhook(request):
    if not verify_signature(request):
        return {"error": "Invalid signature"}, 401
    
    event = request.json
    process_event(event)
    return {"received": True}
```

### 2. Respond Quickly

Return a 2xx response immediately, then process asynchronously:

```python
@app.post("/webhooks/stripe")
def handle_stripe_webhook(request):
    # Verify signature
    verify_stripe_signature(request)
    
    # Return immediately
    event = request.json
    background_task.delay(process_stripe_event, event)
    
    return {"received": True}, 200
```

### 3. Use Idempotency Keys

External services may retry webhooks. Use idempotency:

```python
def process_event(event):
    event_id = event.get("id") or event.get("idempotency_key")
    
    # Check if already processed
    if redis.get(f"webhook:{event_id}"):
        return {"status": "already_processed"}
    
    # Process event
    handle_event(event)
    
    # Mark as processed
    redis.setex(f"webhook:{event_id}", 86400, "1")
```

### 4. Store Raw Payloads

Log incoming webhooks for debugging:

```python
def handle_webhook(request):
    # Store raw payload
    db.webhook_logs.insert({
        "received_at": datetime.utcnow(),
        "headers": dict(request.headers),
        "body": request.get_data(as_text=True)
    })
    
    # Then process
    process_webhook(request.json)
```

### 5. Handle Missing Events

Your webhook endpoint might miss events. Implement reconciliation:

```python
# Daily reconciliation job
def reconcile_stripe_events():
    # Fetch recent events from Stripe
    events = stripe.Event.list(created={"gte": yesterday})
    
    for event in events:
        if not already_processed(event.id):
            process_event(event)
```

### 6. Use HTTPS Only

Webhook endpoints must use HTTPS in production. Spooled will refuse to send to HTTP endpoints.

### 7. SSRF Protection

In production, Spooled validates webhook URLs to prevent Server-Side Request Forgery (SSRF) attacks:

- ❌ Private IP ranges (10.x.x.x, 172.16-31.x.x, 192.168.x.x)
- ❌ Loopback addresses (127.x.x.x, localhost, ::1)
- ❌ Link-local addresses (169.254.x.x, fe80::)
- ❌ Cloud metadata endpoints (169.254.169.254)
- ❌ Internal hostnames (.local, .internal, .corp)
- ❌ HTTP URLs (must use HTTPS)

This ensures webhooks can only target legitimate external services.

---

## Troubleshooting

### Webhook Not Received

1. Check the webhook is still enabled. When all its deliveries fail for a day, it is set to
   `enabled: false` with `last_status: "auto_disabled"` and a `disabled_reason` (see [Automatic Disabling](#automatic-disabling))
2. Check endpoint is publicly accessible
3. Verify HTTPS certificate is valid
4. Check firewall allows incoming connections
5. Verify webhook token is correct

### Signature Verification Failing

1. Ensure you're using the raw request body (not parsed JSON)
2. Check secret hasn't been rotated — or cleared, if something sent `"secret": null` on an update
3. Verify timestamp is within acceptable range (5 minutes)

### Duplicate Events

1. Deliveries arrive **at least once**: skip an `id` you have handled already
2. Use database unique constraints
3. Check for retry scenarios

---

## Next Steps

- [Jobs Guide](./jobs.md) — Processing webhook-created jobs
- [Workers Guide](./workers.md) — Building job processors
- [API Reference](./api-usage.md) — Complete API documentation
