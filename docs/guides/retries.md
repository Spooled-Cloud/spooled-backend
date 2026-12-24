# Retries & Dead Letter Queue Guide

Complete guide to retry configuration and dead letter queue management in Spooled Cloud.

## Table of Contents

1. [Overview](#overview)
2. [Automatic Retries](#automatic-retries)
3. [Backoff Strategies](#backoff-strategies)
4. [Dead Letter Queue](#dead-letter-queue)
5. [DLQ Management](#dlq-management)
6. [Best Practices](#best-practices)

---

## Overview

Spooled provides robust retry handling to ensure reliable job processing:

- **Automatic retries** with configurable limits
- **Exponential backoff** with jitter to prevent thundering herd
- **Dead letter queue (DLQ)** for jobs that exhaust retries
- **Manual retry** capability for DLQ jobs

---

## Automatic Retries

When a job fails, Spooled automatically retries it based on the configuration.

### Retry Flow

```
┌─────────────┐     ┌─────────────┐     ┌─────────────┐
│ Processing  │────▶│   Failed    │────▶│   Pending   │
│   (fails)   │     │             │     │  (delayed)  │
└─────────────┘     └──────┬──────┘     └─────────────┘
                          │
                          │ (max retries exceeded)
                          ▼
                   ┌─────────────┐
                   │ Dead Letter │
                   └─────────────┘
```

### Configure Retries

**Per job:**

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "queue_name": "emails",
    "payload": {"to": "user@example.com"},
    "max_retries": 5
  }'
```

**Per queue (default for all jobs):**

```bash
curl -X PUT https://api.spooled.cloud/api/v1/queues/emails/config \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "max_retries": 3
  }'
```

### Fail a Job

When your worker fails a job, it will be retried:

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs/job_xxx/fail \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "worker_id": "worker-1",
    "lease_id": "lease_from_claim",
    "error": "Connection timeout to SMTP server"
  }'
```

### Skip Retries

REST fail follows the job retry policy. For permanent failures, create the job with `max_retries: 0` or use gRPC `Fail` with `retry: false` from a worker that owns the lease.

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "queue_name": "emails",
    "payload": {"to": "user@example.com"},
    "max_retries": 0
  }'
```

---

## Backoff Strategies

Spooled uses exponential backoff with jitter to prevent thundering herd problems.

### Backoff Formula

The backoff is fixed for every job and queue. It is not configurable:

```
delay = min(2^retry_count seconds, 60 seconds) + random jitter (0-499 ms)
```

`retry_count` is the number of retries already used when the failure happens, so the first failure waits about 1 second.

| Failure # | Base delay | With jitter (approx) |
|-----------|------------|----------------------|
| 1 | 1s | 1-1.5s |
| 2 | 2s | 2-2.5s |
| 3 | 4s | 4-4.5s |
| 4 | 8s | 8-8.5s |
| 5 | 16s | 16-16.5s |
| 6 | 32s | 32-32.5s |
| 7 and later | 60s (cap; 2^6 = 64 is clamped) | 60-60.5s |

**Parameters:**
- base = 1 second, doubling per retry
- maximum delay = 60 seconds
- jitter = 0-499 ms
- A job that lost its worker (lease expired) goes through the same retry or dead-letter decision as a reported failure.
- While a job waits for its backoff its status is `scheduled` (since 0.1.126; it read `pending`). It
  is claimable once `scheduled_at` passes, and counts under `scheduled`, not `pending`, in
  `GET /jobs?status=` and `GET /jobs/stats`.

### What you can and cannot tune

Retry **count** is configurable, per job (`max_retries`) and per queue (`PUT /queues/{name}/config` with `max_retries`). The delay curve is not: there is no per-queue or per-job backoff base, multiplier or maximum. To space retries further apart, fail the job and re-enqueue it yourself with `scheduled_at` set to the time you want.

## Dead Letter Queue

Jobs that fail after exhausting all retries are moved to the Dead Letter Queue (DLQ).

### Why Jobs Go to DLQ

1. **Max retries exceeded** - Failed `max_retries` times
2. **Manual no-retry** - gRPC worker called `Fail` with `retry: false`, or the job was created with `max_retries: 0`
3. **Timeout exceeded** - Job lease expired without completion
4. **Poison pill** - Repeated crashes processing the job

### View DLQ Jobs

```bash
curl "https://api.spooled.cloud/api/v1/jobs/dlq?limit=50" \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

The response is an array of job summaries. The header `X-Has-More: true` says that there is another page. `GET /api/v1/jobs/{id}` returns the payload.

```json
[
  {
    "id": "097e8623-4d2b-421b-879d-7f1c103d71a5",
    "queue_name": "emails",
    "status": "deadletter",
    "priority": 0,
    "attempt": 0,
    "max_retries": 0,
    "job_type": "",
    "last_error": "SMTP server unavailable",
    "created_at": "2026-01-15T10:00:00Z",
    "scheduled_at": null,
    "started_at": "2026-01-15T10:00:01Z",
    "completed_at": null
  }
]
```

### Filter DLQ by Queue

```bash
curl "https://api.spooled.cloud/api/v1/jobs/dlq?queue_name=emails&limit=50" \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

---

## DLQ Management

### Retry a Single Job

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs/job_xxx/retry \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

This:
- Resets retry count to 0
- Moves job back to `pending` status
- Job will be processed by next available worker
- Re-opens the workflow steps that were cancelled because this job failed (they wait again until it
  completes; a step you cancelled yourself stays cancelled) and puts a `failed` workflow back to
  `running`. A running workflow takes a slot of the plan's workflow limit, so the call answers
  `429 QUOTA_EXCEEDED` when none is free (`403 feature_disabled` on a plan without workflows)
- A dead-lettered step of a `cancelled` workflow is refused with `409` (the workflow stays
  cancelled, so its payload must not run)

### Bulk Retry

Retry multiple jobs by ID:

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs/dlq/retry \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "job_ids": ["job_xxx", "job_yyy", "job_zzz"]
  }'
```

Retry all DLQ jobs for a queue:

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs/dlq/retry \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "queue_name": "emails",
    "limit": 100
  }'
```

Retrying a dead-lettered step of a failed workflow restarts that workflow, which
counts against your plan's workflow limit. When no workflow slot is free, such
steps stay in the DLQ and are listed in the response's `skipped_jobs`, and the
other jobs are still retried. If only such steps are left, the request fails
with the workflow limit error. Dead-lettered steps of a `cancelled` workflow are skipped
the same way a single retry refuses them: they stay in the DLQ and are not counted.

### Purge DLQ

Permanently delete DLQ jobs (irreversible):

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs/dlq/purge \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "queue_name": "emails",
    "older_than": "2024-01-01T00:00:00Z",
    "confirm": true
  }'
```

### Export DLQ for Analysis

```bash
curl "https://api.spooled.cloud/api/v1/jobs/dlq?limit=100&offset=0" \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Accept: application/json" \
  > dlq_export.json
```

---

## Best Practices

### 1. Set Appropriate Retry Counts

| Job Type | Suggested Retries |
|----------|-------------------|
| Email sending | 3-5 |
| Payment processing | 5-10 |
| External API calls | 3 |
| File processing | 2-3 |
| Webhooks | 5-10 |

### 2. Distinguish Temporary vs Permanent Failures

```python
# Python SDK: return to complete the job, raise to fail it.
@worker.process
def handle(ctx):
    # A temporary failure (ConnectionError, ...) is retried by the job's policy.
    # For a permanent one, create that class of jobs with max_retries=0, or
    # fail it over gRPC with retry=False.
    return process_job(ctx.payload)
```

### 3. Monitor DLQ Growth

Set up alerts for:

```promql
# Alert if jobs reached the DLQ in the last 5 minutes
increase(spooled_jobs_deadlettered_total[5m]) > 0

# Alert if DLQ growing fast
rate(spooled_jobs_deadlettered_total[5m]) > 1
```

### 4. Review DLQ Regularly

- Set up a daily/weekly DLQ review process
- Look for patterns in failure reasons
- Fix root causes before bulk retrying

### 5. Use Completion Webhooks for Failures

Get notified when jobs fail completely:

```bash
curl -X POST https://api.spooled.cloud/api/v1/outgoing-webhooks \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "DLQ Alerts",
    "url": "https://api.example.com/webhooks/job-failures",
    "events": ["job.failed"],
    "secret": "your_webhook_secret"
  }'
```

### 6. Implement Circuit Breakers

For external service calls, implement circuit breakers:

```python
from circuitbreaker import circuit

@circuit(failure_threshold=5, recovery_timeout=60)
def call_external_api(data):
    return requests.post("https://api.external.com", json=data)

@worker.process
def handle(ctx):
    # While the circuit is open this raises CircuitBreakerError: the job fails
    # and is retried later by its policy.
    call_external_api(ctx.payload)
```

---

## Retry State Inspection

### Get Job with Retry History

```bash
curl https://api.spooled.cloud/api/v1/jobs/job_xxx?include=history \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY"
```

Response:

```json
{
  "id": "job_xxx",
  "status": "deadletter",
  "retry_count": 5,
  "max_retries": 5,
  "history": [
    {"status": "pending", "at": "2024-01-15T10:00:00Z"},
    {"status": "processing", "at": "2024-01-15T10:00:01Z"},
    {"status": "failed", "at": "2024-01-15T10:00:05Z", "error": "Connection timeout"},
    {"status": "pending", "at": "2024-01-15T10:00:06Z"},
    {"status": "processing", "at": "2024-01-15T10:00:08Z"},
    {"status": "failed", "at": "2024-01-15T10:00:12Z", "error": "Connection timeout"},
    ...
    {"status": "deadletter", "at": "2024-01-15T10:05:00Z"}
  ]
}
```

---

## Next Steps

- [Jobs Guide](./jobs.md) — Job creation and processing
- [Workers Guide](./workers.md) — Build production workers
- [Monitoring](./operations.md) — Monitor retry metrics
- [API Reference](./api-usage.md) — Complete API documentation
