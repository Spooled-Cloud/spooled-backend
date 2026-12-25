# Spooled Backend Operations Guide

This guide covers operational configuration, tuning, and best practices for running Spooled Backend in production.

## Table of Contents

1. [Connection Pooling (PgBouncer)](#connection-pooling-pgbouncer)
2. [Rate Limiting & Backpressure](#rate-limiting--backpressure)
3. [Redis Configuration](#redis-configuration)
4. [Queue Partitioning](#queue-partitioning)
5. [Autovacuum Tuning](#autovacuum-tuning)
6. [Monitoring & Alerting](#monitoring--alerting)
7. [Security Configuration](#security-configuration)
8. [Backup & Disaster Recovery](#backup--disaster-recovery)

---

## Connection Pooling (PgBouncer)

### Why PgBouncer?

PostgreSQL connections are expensive (each uses ~5-10MB RAM). PgBouncer provides:
- Connection multiplexing (1000+ app connections → 50 DB connections)
- Transparent failover
- Connection reuse

### Configuration

The development stack (`docker-compose.yml`) runs PgBouncer with these settings; its image reads them
without a `PGBOUNCER_` prefix. The Kubernetes manifests use the same image with a larger pool
(`k8s/base/pgbouncer.yaml`). `docker-compose.prod.yml` has no pooler.

| Variable | Value | Description |
|----------|-------|-------------|
| `POOL_MODE` | `transaction` | Pool connections per transaction (recommended) |
| `MAX_CLIENT_CONN` | `1000` | Max client connections to PgBouncer |
| `DEFAULT_POOL_SIZE` | `25` | Connections per database/user |
| `RESERVE_POOL_SIZE` | `5` | Extra connections for bursts |
| `MAX_PREPARED_STATEMENTS` | `200` | Needed in transaction mode: the server uses prepared statements |

### Application Configuration

```bash
# Use PgBouncer for application connections
DATABASE_URL=postgres://user:pass@pgbouncer:5432/spooled

# Use a direct connection for migrations: an index build can take longer than the pooler's timeouts
DATABASE_DIRECT_URL=postgres://user:pass@postgres:5432/spooled
```

---

## Rate Limiting & Backpressure

### Global Rate Limits

These two size the limiter of unauthenticated public routes. Authenticated requests are limited by the
organization's plan (below).

| Variable | Default | Description |
|----------|---------|-------------|
| `RATE_LIMIT_REQUESTS_PER_SECOND` | `100` | Public routes: requests per second per client |
| `RATE_LIMIT_BURST_SIZE` | `200` | Burst capacity for sudden traffic |
| `RATE_LIMIT_FAIL_CLOSED` | `true` with `REDIS_URL` outside development, else `false` | `true` refuses requests (`429`, gRPC `RESOURCE_EXHAUSTED`) while Redis cannot answer, instead of letting them through without a limit. Set `false` on a private install that should rather go on without limits (default up to 0.1.133) |

**While Redis is down** and `RATE_LIMIT_FAIL_CLOSED` is `true`, new work is refused with a `429` and
`Retry-After: 5`: enqueues, claims, inbound webhooks, reads, the dashboard and the admin API.
`/health/ready` stays `200`, so a load balancer does not take the server out. What only reports on work
that was taken before is answered as usual: `complete`, `fail`, `release` and `heartbeat` of a job, the heartbeat of a
worker (REST and gRPC), and the events Stripe sends to `/api/v1/billing/webhook`. Otherwise every job that
is running when Redis fails would lose its lease and run a second time.

### Per-Client Rate Limiting

Rate limits are tracked per client:
- **Organization**: authenticated routes share one token bucket per organization, sized by the plan
  (requests per second and burst; see [API Reference > Rate Limits](./api-usage.md#rate-limits)).
  REST and gRPC calls count in the same bucket, and in the same window of a key
- **API Key**: an optional per-key `rate_limit` in requests per **minute**, checked first, then the
  organization bucket (a request the key refuses spends no organization token; it can only lower the limit)
- **IP Address**: See [Client IP Resolution](#client-ip-resolution) below. It also keys the
  failed-auth budget, `check-email`, `check-slug` and the limits on signing in by email
  (see below).
  An IPv6 client counts as its whole /64.
- There is no User-Agent fallback: an unidentified caller is keyed on its TCP peer address.

**Signing in by email** has limits of its own. They are counted in Postgres (table `sign_in_counts`),
so they hold without Redis and over all servers, and `RATE_LIMIT_FAIL_CLOSED` does not concern them.
Over a limit the answer is `429 RATE_LIMIT_EXCEEDED` with `Retry-After`.

| Limit | Counted per |
|---|---|
| 3 codes a minute, 10 an hour (`POST /auth/email/start`) | client |
| 5 codes an hour for the same address | client and address |
| 5 wrong codes, 5 more with each new mail, at most 10 an hour (`POST /auth/email/verify`) | client and address |
| 20 mails an hour; after that asking keeps the mailed code valid and sends nothing | address |
| 40 wrong codes an hour, 120 as long as a client is at its first two | address, over all clients that did not sign in with it in the last 90 days |
| 300 wrong codes a day | address, over the same clients |
| 120 wrong codes; asking again makes a new code then | code, over the same clients |
| 5 billing-email codes an hour (`POST /organizations/billing-email/verification`) | organization |
| 10 billing-email codes an hour | client |
| 50 wrong billing-email codes an hour | address |

One code is valid per address, and asking again mails the same one. So a stranger who asks for codes
or types wrong ones for somebody else's address takes nothing away from its owner. Only the two limits
on wrong codes per address can stop an owner, for up to an hour or a day, and only when more than 40
networks guess at the address and the owner uses a network that never signed in with it before; an API
key still works then.

Authenticated REST responses that went through the organization or key limiter also carry
`X-RateLimit-Limit`, `X-RateLimit-Remaining`, `X-RateLimit-Reset` (a Unix time in seconds) and
`X-RateLimit-Scope` (`organization` or `api_key`); a `429` from that limiter has them too, with
`Remaining` 0. They are left out on public and admin routes, without Redis, and when a check was
skipped because Redis failed while `RATE_LIMIT_FAIL_CLOSED` is off. If a proxy or CDN sits in front,
let them through: dashboards and SDKs read them. The CORS layer exposes them to browsers (see
[CORS Configuration](#cors-configuration)). They add no metrics; the limiter's cost is the same
Redis calls as before (the token-bucket script now also returns the time to the next token).

### Client IP Resolution

For unauthenticated traffic the limiter buckets by client IP, and so do the limits on signing in.
**Behind a proxy you have to name the header that carries it.** The address of a client is:

1. The header named by `TRUSTED_CLIENT_IP_HEADER`, whoever the request comes from.
2. The entry of `X-Forwarded-For` that the outermost of your `TRUSTED_PROXY_HOPS` proxies wrote,
   counted from the **right**.
3. The address of the connection.

Nothing is guessed: without a setting no header is read, and behind a proxy all clients then share
the proxy's address, that is one rate limit and one limit on sign-in codes. (Up to 0.1.133
`CF-Connecting-IP` and `X-Real-IP` were read by default from a proxy in a private network. Most
proxies pass the first one on as the client sent it, so a client could choose its own limits.) The
server writes a warning when it sees such a header from a private address and none is named.

| In front of the backend | Setting | Why |
|---|---|---|
| Nothing, clients connect directly | none | the connection is the client |
| Cloudflare, also through `cloudflared` | `TRUSTED_CLIENT_IP_HEADER=CF-Connecting-IP` | Cloudflare writes it on every request |
| nginx | `TRUSTED_CLIENT_IP_HEADER=X-Real-IP` | only with `proxy_set_header X-Real-IP $remote_addr;` in the `location`: without that line nginx passes on what the client sent |
| Traefik | `TRUSTED_CLIENT_IP_HEADER=X-Real-IP` | Traefik replaces it unless the caller is listed in `forwardedHeaders.trustedIPs`, or `forwardedHeaders.insecure` is on |
| Kubernetes with ingress-nginx or Traefik | `TRUSTED_CLIENT_IP_HEADER=X-Real-IP` | the shipped `spooled-config` sets it |
| Cloudflare, then nginx, Traefik or an ingress | `TRUSTED_CLIENT_IP_HEADER=CF-Connecting-IP` | `X-Real-IP` holds Cloudflare's address there. The inner proxy must accept connections from Cloudflare only |
| A proxy that only appends to `X-Forwarded-For` | `TRUSTED_PROXY_HOPS=1` | the number of **your own** proxies that append; its leftmost entry is whatever the caller sent |

Name only a header that your proxy overwrites on every request, and let nobody reach the backend
around the proxy: the named header is believed from every connection. A value that is no address is
ignored. An IPv6 address is reduced to its /64 (an IPv4-mapped address to plain IPv4), because one
subscriber is usually handed a whole /64.

To check it, call `GET /api/v1/auth/check-email?email=a@example.com` eleven times within a minute from
one client: the eleventh is a `429`, and a second client in another network still gets a `200`.

### Request Size Limits

| Limit | Value | Description |
|-------|-------|-------------|
| Request body | `2 MiB` | Default body limit of every route (axum) |
| `POST /api/v1/jobs/bulk` body | up to `32 MiB` | 100 jobs x the largest plan payload cap (+ 4 KiB each), clamped between 2 and 32 MiB; split bigger batches |
| `MAX_PAYLOAD_SIZE` | `1 MB` | Maximum job payload size |
| `MAX_WEBHOOK_PAYLOAD_SIZE` | `5 MB` | Webhook payload check in the handler; the 2 MiB request body limit above is reached first, so 5 MB is not reachable |

### Queue-Level Controls

```bash
# Pause a queue to stop processing
curl -X POST /api/v1/queues/emails/pause

# Resume processing
curl -X POST /api/v1/queues/emails/resume

# Configure queue limits
curl -X PUT /api/v1/queues/emails/config \
  -d '{"max_retries": 5, "default_timeout": 600, "rate_limit": 50}'
```

`rate_limit` is accepted, validated, stored and returned, but it is **not enforced yet**: no claim
path throttles a queue by it. The only enforced rate limits are the plan's request limit and an
API key's `rate_limit` (requests per minute, checked before the plan limit, so it can only lower it). A custom rate limit of
`0` blocks the organization (`429`, `Retry-After: 60`) instead of allowing one request per second (0.1.126).

### Backpressure Indicators

Monitor these metrics for backpressure:

| Metric | Warning | Critical | Action |
|--------|---------|----------|--------|
| `spooled_job_max_age_seconds` | > 300s | > 900s | Add workers or scale |
| `spooled_jobs_pending` | Growing | > 10,000 | Check worker capacity |
| `spooled_database_connections_active / spooled_database_connections_max` | > 80% | > 95% | Increase pool size |

#### Job list timeouts

`GET /jobs` and `GET /jobs/dlq` run in a read-only transaction under a statement timeout,
`DATABASE_LIST_STATEMENT_TIMEOUT_MS` (default 5000; `0` is refused at startup because Postgres reads
it as no timeout). Postgres cancels the statement itself, so a client that disconnected does not leave
a long scan running. A list it stopped answers `400` with code `QUERY_TIMEOUT` and logs a warning,
`Job list stopped by the list statement timeout` (with `timeout_ms`); it shows in
`spooled_api_requests_total{status="4xx"}` and not as a 5xx. A steady trickle usually means one
organization lists a very large `jobs` table with a broad `q` and no created window or queue; the
fix is on the caller's side. Raise the setting only if the database can take the load: a list holds a
pool connection for as long as it runs. The job-type search (`job_type`, `q`) reads
`idx_jobs_org_job_type`; check it is valid after the upgrade (see [Deployment](./deployment.md),
"0.1.122 checks").

---

## Redis Configuration

### Jobs without Redis

Workers find their jobs by asking for them (`POST /jobs/claim`, gRPC `Dequeue`), and `StreamJobs` looks
into the database once a second. Redis has no part in that: when it is down, jobs run as before, and only
the realtime events are lost.

### Redis Tuning

```bash
# In docker-compose or redis.conf
maxmemory 256mb
maxmemory-policy allkeys-lru
appendonly yes
appendfsync everysec
```

---

## Queue Partitioning

> **Warning: the live `jobs` table is not partitioned, and nothing in Spooled reads or writes
> `jobs_partitioned`.** Migration `20241209000009_partitioned_jobs.sql` creates that second,
> empty table as scaffolding. Do **not** follow the
> "swap tables" notes at the end of that migration (`ALTER TABLE jobs RENAME TO jobs_legacy;
> ALTER TABLE jobs_partitioned RENAME TO jobs;`) on a deployment you care about:
>
> - **Idempotency breaks.** PostgreSQL requires a unique index on a partitioned table to
>   contain the partition key, so the index on `jobs_partitioned` is
>   `(organization_id, idempotency_key, created_at)`: unique per key *and* creation time, which
>   no two jobs share, so a repeated key is no longer caught. Spooled's enqueue statements use
>   `ON CONFLICT (organization_id, idempotency_key) WHERE idempotency_key IS NOT NULL`, which
>   needs a unique index on exactly those columns (`idx_jobs_idempotency` on the real `jobs`
>   table); on the swapped table there is none to infer, and enqueueing fails.
> - **The copy fails.** `jobs_partitioned` lacks columns that `jobs` has gained
>   (`completion_webhook`, `workflow_id`, `workflow_step`, `dependency_mode`,
>   `completion_webhook_secret`, `lease_duration_secs`), so `INSERT INTO jobs_partitioned
>   SELECT * FROM jobs` does not run.
> - **Integrity is lost.** It has none of the foreign keys to `jobs(id)` (job history,
>   dependencies, schedule runs, `parent_job_id`; a primary key of `(id, created_at)` cannot be
>   referenced by `id` alone), none of the CHECK constraints and none of the triggers that
>   workflow progress, dependent-job release and the worker counters rely on.
>
> Partitioning the live table would need a purpose-built migration, planned and tested against a
> copy of production data; it is deferred (BEJOB-17). There is nothing to schedule or maintain.

### Data Retention Sweeps

The scheduler removes old data every 5 minutes, per organization, using the plan's retention. The days
below are the built-in ones. `SPOOLED_PLAN_<TIER>_JOB_RETENTION_DAYS` and
`SPOOLED_PLAN_<TIER>_HISTORY_RETENTION_DAYS` change them for a plan, and
`custom_limits.job_retention_days` / `history_retention_days` for one organization. The server logs the
days in force at its start (`Finished data is deleted after this time`):

| Data | Retention | Notes |
|------|-----------|-------|
| Completed and cancelled jobs | Job retention (Free 3 days, Starter 14, Pro 30, Enterprise 90) | A step of a workflow that still exists is kept, and goes with it |
| Failed and dead-lettered jobs | Job retention | Kept while a pending, scheduled or processing job waits on them, and while their workflow exists (a failed workflow stays retryable until it is purged) |
| Jobs that did not start before their `expires_at` | None: removed on the next pass | A job that already ran and waits for a retry is dead-lettered instead |
| Workflows | Job retention, after they finish | Their steps are removed in the same pass |
| `schedule_runs`, job history, delivery history | History retention (Free 1 day, Starter 7, Pro 30, Enterprise 90) | |
| Workers | 7 days after going `offline` | Kept while a job is still assigned to them |

Each statement is a bounded batch (5,000 jobs, 10,000 rows of the other kinds) and is repeated for up to
20 seconds while there is more, beginning with another organization each time. A backlog (a plan
downgrade, a lowered override) is worked off in several short transactions, over several passes if it
takes longer. Rows another transaction holds, or that
a retry just changed, are skipped and picked up on a later pass. Deleted rows leave free space
for reuse; the table files shrink only after `VACUUM FULL` or `pg_repack`.

---

## Checks that were left out

Migrations add checks to `workflows`, `schedule_runs`, `schedules` and `jobs`. A row that does not fit, because
somebody changed it by hand, does not stop the start: the check is left out, or applies to new and changed rows
only, and every start logs `Some checks of the database do not apply` with their names. This shows them:

```sql
SELECT name, c.convalidated
FROM unnest(ARRAY['workflows_status_check', 'schedule_runs_status_check',
                  'schedules_job_values_check', 'jobs_dependency_mode_check']) AS name
LEFT JOIN pg_constraint c ON c.conname = name
WHERE c.convalidated IS NOT TRUE;
```

Correct the rows, then add the check with the `ALTER TABLE` of its migration (`migrations/202612251100*.sql` to
`202612251103*.sql`), and run `ALTER TABLE <table> VALIDATE CONSTRAINT <name>;`.

---

## Autovacuum Tuning

High-churn tables have aggressive autovacuum settings:

| Table | `vacuum_scale_factor` | Description |
|-------|----------------------|-------------|
| `jobs` | `0.02` (2%) | Very high update rate |
| `workers` | `0.02` (2%) | Frequent heartbeats |
| `job_history` | `0.05` (5%) | Insert-heavy |
| `schedules` | `0.05` (5%) | Moderate updates |
| `queue_config` | `0.20` (20%) | Rarely changes |

### Monitoring Autovacuum

```sql
-- Check dead tuple count
SELECT schemaname, relname, n_dead_tup, last_autovacuum
FROM pg_stat_user_tables
WHERE n_dead_tup > 10000
ORDER BY n_dead_tup DESC;

-- Check autovacuum activity
SELECT * FROM pg_stat_progress_vacuum;
```

### Manual Vacuum

If dead tuples accumulate:

```sql
-- Analyze and vacuum specific table
VACUUM ANALYZE jobs;

-- Full vacuum (requires exclusive lock - use during maintenance)
VACUUM FULL jobs;
```

---

## Monitoring & Alerting

### Key Metrics

| Metric | Description | Alert Threshold |
|--------|-------------|-----------------|
| `spooled_job_max_age_seconds` | How long the oldest job has waited that a worker could take now; 0 when none waits. Delayed jobs count from the time they are due, workflow steps from their release; blocked jobs and paused queues do not count | > 300s warning, > 900s critical |
| `spooled_jobs_pending` | Queue depth, counted in the database every 15 seconds | Growing trend |
| `spooled_pending_deletion_age_seconds` | How long the oldest deletion of a large queue or organization has been under way (`pending_deletions`); 0 when there is none | > 3600 warning: it fails again and again, see the log line `A deletion stopped` |
| `spooled_workers_healthy` | Healthy workers | == 0 critical |
| `spooled_jobs_deadlettered_total` | DLQ rate | > 5 in 15 min |
| `spooled_api_request_duration_seconds` | API latency | p99 > 1s |
| `spooled_database_connections_active` / `spooled_database_connections_max` | Pool usage | > 80% warning, > 95% critical |
| `spooled_outgoing_webhook_deliveries_dropped_total` | Org webhook events that were not stored: too many at once, 10,000 deliveries of the webhook waiting, or a database error | Any increase |
| `spooled_outgoing_webhook_queue_depth` | Webhook events in memory, on their way into the database. What waits there to be sent: `SELECT count(*) FROM outgoing_webhook_deliveries WHERE next_attempt_at IS NOT NULL` | Close to 16 x `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES` (1,024 by default). A large sweep or deletion alone keeps it at a quarter of that for some seconds |
| `spooled_outgoing_webhook_deliveries_in_flight` | Webhook requests in flight | At `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES` for long |
| `spooled_completion_webhooks_dropped_total` | The same for the completion webhooks of jobs | Any increase |

`spooled_api_requests_total{method,route,status}` and `spooled_api_request_duration_seconds{method,route}` use the matched route template (`unmatched` for 404s) and a status class (`2xx`, `4xx`, ...). There is no Redis metric.

### Health, Supervision and Shutdown

- `GET /health` answers `503` (same JSON body) while the database is down, so `curl -f` healthchecks fail. A Redis outage, a stopped gRPC server or a stalled scheduler keep `200` and show as `"cache": false`, `"grpc": false` or `"scheduler": false` with `"status": "degraded"`. `/health/live` and `/health/ready` are unchanged.
- The process exits non-zero (so `restart: unless-stopped` or the orchestrator restarts it) when the gRPC port is busy or the gRPC TLS certificate or key is bad, and when the gRPC server, the scheduler or the metrics server stops. A `METRICS_PORT` that cannot be bound therefore causes a restart loop.
- On SIGTERM realtime streams and job streams end at once and their clients connect again (WebSocket close code `1001`, gRPC `UNAVAILABLE`); no job stream claims another job. The gRPC health status turns `NOT_SERVING`, in-flight gRPC calls get up to 10 s while HTTP drains, and the whole shutdown is bounded by 30 s before the database pool is closed. Give the container at least 40 s: `docker-compose.prod.yml` sets `stop_grace_period: 40s`; the Kubernetes base manifest sets `terminationGracePeriodSeconds: 40` (raise both together if you lengthen the shutdown).
- gRPC health (`grpc.health.v1`, whole server and each service) follows database reachability, checked every 10 s. Redis state is deliberately not part of it.
- Every Redis call is capped at 500 ms, so a stalled Redis degrades features (rate limiting, session revocation, API-key cache) instead of stalling requests. See the [Redis runbook](./runbooks/redis-unavailable.md).

### Prometheus Scrape Config

```yaml
- job_name: 'spooled-backend'
  static_configs:
    - targets: ['spooled-backend:9090']
  metrics_path: '/metrics'
  scrape_interval: 10s
  # Needed when the backend has METRICS_TOKEN set
  # authorization: { type: Bearer, credentials: 'your-metrics-token' }
```

The bundled Prometheus in `docker-compose.prod.yml` does this itself: it reads `METRICS_TOKEN`, sends it as a bearer credential, and loads the alert rules from `docker/prometheus/spooled-rules.yml` (mounted from the checkout; a single downloaded compose file has no rules directory and therefore loads no rules).

### Grafana Dashboard

Pre-built dashboard at: `docker/grafana/dashboards/spooled-overview.json`

Panels include:
- Job throughput (enqueue/complete/fail rates)
- Queue depth (pending/processing)
- Latency percentiles (p50/p95/p99)
- Worker health
- Database connections
- Error rates

### Alertmanager Configuration

No compose file starts an Alertmanager: firing alerts show in Prometheus under `/alerts` and
nothing sends them anywhere. To be notified, run [Alertmanager](https://prometheus.io/docs/alerting/latest/configuration/)
with your own receivers and add it to the Prometheus configuration:

```yaml
alerting:
  alertmanagers:
    - static_configs:
        - targets: ["alertmanager:9093"]
```

The table is a suggestion for its routes.

#### Alert Severity Levels

| Severity | Response Time | Notification Channel | Repeat Interval |
|----------|---------------|---------------------|-----------------|
| Critical | Immediate (10s group wait) | PagerDuty/SMS/Phone | 1 hour |
| Warning | 30 seconds | Slack/Email | 4 hours |

#### Critical Alerts (Page-Worthy)

These alerts require immediate attention:

| Alert | Condition | Action |
|-------|-----------|--------|
| `NoHealthyWorkers` | No workers reporting healthy | Check worker processes, network, deployments |
| `DatabaseConnectionsCritical` | > 95% of the pool in use | Scale pool, investigate connection leaks |
| `CriticalJobFailureRate` | > 25% job failure rate | Check job handlers, payloads, downstream services |
| `JobQueueBacklogCritical` | Oldest job > 15 min | Scale workers, check processing bottlenecks |
| `CriticalAPILatency` | p99 > 5 seconds | Check database, reduce load, scale |
| `AllWorkersDegraded` | Workers active but unhealthy | Check network, heartbeat issues |

#### Warning Alerts (Non-Urgent)

These alerts indicate issues that need attention but aren't emergencies:

| Alert | Condition | Action |
|-------|-----------|--------|
| `JobQueueBacklog` | Oldest job > 5 min | Monitor, consider scaling |
| `HighJobFailureRate` | > 10% job failure rate | Investigate failing jobs |
| `JobsDeadlettered` | > 5 DLQ jobs in 15 min | Check DLQ, investigate patterns |
| `HighAPILatency` | p99 > 1 second | Monitor, optimize queries |
| `WorkerCountDrop` | > 50% workers lost | Check deployments, scaling events |
| `JobAccumulationRate` | Enqueue > completion rate | Plan capacity increase |

#### Setting Up Notifications

1. **Email**: Uncomment `email_configs` and configure SMTP in `alertmanager.yml`
2. **Slack**: Add Slack webhook URL to `slack_api_url` and configure `slack_configs`
3. **PagerDuty**: Add service key to `pagerduty_configs` for critical alerts

Example Slack configuration:

```yaml
receivers:
  - name: 'critical-alerts'
    slack_configs:
      - channel: '#alerts-critical'
        api_url: 'https://hooks.slack.com/services/YOUR/WEBHOOK/URL'
        send_resolved: true
        title: '{{ if eq .Status "firing" }}🚨{{ else }}✅{{ end }} {{ .GroupLabels.alertname }}'
```

#### Testing Alerts

Run the alert testing script to verify alerts fire correctly:

```bash
./loadtest/test-alerts.sh
```

---

## Security Configuration

### TLS/HTTPS

In production, webhooks require HTTPS:

```bash
# Enable HSTS header
ENABLE_HSTS=true

# Webhooks check X-Forwarded-Proto header
# Configure your reverse proxy to set this header
```

### CORS Configuration

Development mode: Allow any origin
Production mode: Restricted to configured origins

```bash
# Set allowed origins in production
CORS_ALLOWED_ORIGINS=https://app.yourdomain.com,https://admin.yourdomain.com
```

Both the production and the development CORS layer expose these response headers to browsers:
`X-RateLimit-Limit`, `X-RateLimit-Remaining`, `X-RateLimit-Reset`, `X-RateLimit-Scope`,
`Retry-After`, `X-Request-Id` and `X-Has-More`. Without that a cross-origin dashboard could not read
any of them. A proxy in front that rewrites CORS headers must keep `Access-Control-Expose-Headers`.

### JWT Security

```bash
# Production requires minimum 32 character secret
JWT_SECRET=your-very-long-and-random-secret-at-least-32-chars
JWT_EXPIRATION_HOURS=24
```

### Billing Webhook Security

```bash
# Required for Stripe billing webhooks (subscription management)
STRIPE_BILLING_WEBHOOK_SECRET=whsec_your-stripe-secret-min-16-chars
```

The billing endpoint `/api/v1/billing/webhook` must be subscribed to these Stripe events:
`checkout.session.completed`, `checkout.session.async_payment_succeeded`,
`checkout.session.async_payment_failed`, `customer.subscription.created`,
`customer.subscription.updated`, `customer.subscription.deleted`, `invoice.paid` and
`invoice.payment_failed`. Without the two `async_payment_*` events a checkout paid by a delayed
method (SEPA, ACH) is never linked to its organization, and a customer who had a subscription before
keeps the plan of a debit that failed until Stripe stops trying.

**A first bank debit that fails.** A customer who had a subscription before has the plan before the
debit arrives. On `checkout.session.async_payment_failed` the server asks Stripe whether the invoice of
that checkout is still open. If it is, the subscription is canceled and the organization goes back to the
free plan, or stays on the subscription or the operator's plan it has. The customer can buy again. A
failed renewal is not affected: Stripe tries again, and the plan stays meanwhile. For a customer who
never had a subscription here nothing is canceled, and the log names the subscription.

A paid plan is bought through `POST /api/v1/billing/checkout`, which creates a Checkout Session
bound to the authenticated organization. Variables: `STRIPE_SECRET_KEY`, `STRIPE_STARTER_PRICE_ID`, `STRIPE_PRO_PRICE_ID` (checkout answers 503
without them) and the optional `FRONTEND_URL` (where Checkout returns the customer,
default `https://spooled.cloud`).

**Selling a plan by hand.** There are two ways:

- A Stripe Payment Link for one of the two plan prices, with the metadata `spooled_org_id` set to the id
  of the organization. It works like a checkout: it links the customer and replaces the subscription the
  organization has. Make one link per organization, limit it to one payment, and deactivate it afterwards.
- Any subscription in Stripe, linked with `PATCH /api/v1/admin/organizations/{id}` and
  `{"stripe_customer_id": "cus_...", "stripe_subscription_id": "sub_..."}`.

A payment that does not name its organization in the metadata changes nothing. The log says `A checkout
was paid that names no organization`, with the ids for the `PATCH`. A `client_reference_id` in the address
of a link and the email of the payer are ignored: anybody can type them. Later events of a customer that
no organization is linked to are answered `409` while they are less than an hour old, so Stripe shows them
as failed and sends them again (a checkout may still be on its way), and `200` after that. Linking reads
the subscription from Stripe, so nothing is lost by it.

**Changing the plan through a checkout.** The old subscription is cancelled as soon as the new one is paid.
Stripe credits the unused time to the balance of the same customer, and the balance pays for the next
invoices; it is never paid out. The credit is given only when the running period was paid in full through
Stripe, at the current price, and was neither refunded nor disputed. In every other case (a trial, an
unpaid invoice, a discount, a period paid from the balance, another customer, an error while asking
Stripe) the old subscription is cancelled without a credit, and the log names the reason. A cancel, or the
deletion of an organization, gives no credit. A restricted `STRIPE_SECRET_KEY` must be allowed to read
invoices, payment intents and charges, else there is never a credit.

**A payment that fails.** The organization keeps its plan while Stripe tries again (`past_due`). It goes back
to the free plan when Stripe cancels the subscription or marks it `unpaid`, so the retry settings in Stripe
decide how long that takes.

Two error log lines ask for a look into the Stripe dashboard, because somebody paid and got nothing:

- `A checkout was paid for a deleted organization`: its subscription was cancelled, the payment was
  **not** refunded. The line names the session and the subscription.
- `A checkout was paid for an organization that does not exist here`: the session was not created by
  this server, for example by another install on the same Stripe account. Nothing was cancelled.

A plan set with `PATCH /api/v1/admin/organizations/{id}` (`plan_tier`) is kept when Stripe reports
something else later. To hand the plan back to Stripe, set the plan the subscription pays for.

### Login Codes: Turnstile

`TURNSTILE_SECRET_KEY` turns on a Cloudflare Turnstile check for `POST /api/v1/auth/email/start`:
the request must carry a valid `turnstile_token`, else `400 CAPTCHA_FAILED` (an unreachable
Turnstile counts as failed). Keep it unset until the website and the dashboard both render the
widget and send the token. The per-client throttle on that route applies either way.

### Custom Webhook Security

Organizations can configure a webhook token in their settings. When set, incoming
custom webhooks must include the `X-Webhook-Token` header with the correct value.

---

## Environment Variable Reference

### Server

| Variable | Default | Description |
|----------|---------|-------------|
| `HOST` | `0.0.0.0` | Bind address |
| `PORT` | `8080` | REST API port |
| `GRPC_PORT` | `50051` | gRPC API port (HTTP/2 + Protobuf) |
| `METRICS_PORT` | `9090` | Prometheus metrics port |
| `RUST_ENV` | `production` | Environment (development/staging/production); unset or unknown means production |
| `EXTERNAL_URL` | Unset | Public base URL of the API |
| `CORS_ALLOWED_ORIGINS` | spooled.cloud origins | Comma-separated allowed origins; blank keeps the default list, so self-hosters on their own domain must set it for the dashboard |
| `ENABLE_HSTS` | `false` | Send `Strict-Transport-Security` (only behind HTTPS) |
| `METRICS_TOKEN` | Unset | Bearer token required on `/metrics` (and sent by the bundled Prometheus) |

`docker-compose.prod.yml` forwards the settings in this table as `${NAME:-default}`. A blank value counts as unset for numeric, flag and optional-string settings, so forwarding an empty variable changes nothing.

Switches take `true`, `1`, `yes` or `on`, and `false`, `0`, `no` or `off`, in any case. A switch, number or name (`EMAIL_PROVIDER`, `REGISTRATION_MODE`) that cannot be read ends the start with a message that names it.

### Database

| Variable | Default | Description |
|----------|---------|-------------|
| `DATABASE_URL` | Required | PostgreSQL URL (via PgBouncer) |
| `DATABASE_DIRECT_URL` | Optional | Direct PostgreSQL URL, bypassing PgBouncer. When set, migrations run over it (two connections: one holds the migration lock) instead of `DATABASE_URL`; blank = unset. Recommended behind a pooler |
| `DATABASE_MAX_CONNECTIONS` | `25` | Connection pool max |
| `DATABASE_MIN_CONNECTIONS` | `5` | Connection pool min |
| `DATABASE_ACQUIRE_TIMEOUT_SECS` | `30` | How long a request waits for a pooled connection |
| `DATABASE_LIST_STATEMENT_TIMEOUT_MS` | `5000` | Statement timeout of the job list reads (`GET /jobs`, `GET /jobs/dlq`), set with `SET LOCAL` in each list's own read-only transaction. Postgres stops a list that runs longer (also one whose client went away) and the API answers `400 QUERY_TIMEOUT`; `0` is refused because Postgres reads it as no timeout |
| `DATABASE_TEST_BEFORE_ACQUIRE` | `false` | Validate each connection on every checkout (adds about 5 ms). Off, only one that was idle for a second or longer is validated, so that a restart of the database or the pooler fails no request |

Postgres connections use TLS when the URL asks for it (`sslmode=require` / `verify-*`), and Redis when the URL is `rediss://` (rustls with the ring provider and the bundled public web roots; a private CA may need a different root setup). Plain `postgres://` and `redis://` URLs behave as before.

### Redis

| Variable | Default | Description |
|----------|---------|-------------|
| `REDIS_URL` | `redis://localhost:6379` | Redis connection URL |
| `REDIS_POOL_SIZE` | `10` | Connection pool size |

### Workers

| Variable | Default | Description |
|----------|---------|-------------|
| `WORKER_HEARTBEAT_INTERVAL_SECS` | `10` | Heartbeat frequency |
| `WORKER_LEASE_DURATION_SECS` | `30` | Default job lease for a REST claim or heartbeat that sets none |
| `GRPC_DEFAULT_LEASE_DURATION_SECS` | `300` | Lease for gRPC `Dequeue` / `StreamJobs` / `ProcessJobs` claims when the request sets none (`0` or blank = 300; at most 3600 s; at or below `WORKER_HEARTBEAT_INTERVAL_SECS` the server refuses to start). Returned by gRPC `Register`. Kept at 300 by default because the Go SDK's `StreamJobs` cannot send a lease |
| `WORKER_MAX_CONCURRENCY` | `5` | Max jobs per worker |

### Outgoing Webhooks

| Variable | Default | Description |
|----------|---------|-------------|
| `OUTGOING_WEBHOOK_MAX_ATTEMPTS` | `5` | Delivery attempts per event before giving up: 10 seconds, 1, 5 and 25 minutes apart, every later one an hour |
| `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES` | `64` | Webhook requests in flight per server, completion webhooks of jobs included. One webhook gets at most a quarter. Also sizes the memory for events that are not stored yet: 16 per request, and 4 more for those of the server's own sweeps, of dead-letter purges and of queue deletions. An event of a request that finds no place is dropped and counted; a sweep waits for places, up to 15 seconds in all |

Deliveries wait in `outgoing_webhook_deliveries` (`next_attempt_at` is set) and any server sends them, so a
restart loses none. A server that stops lets the requests in flight end; what it had taken when it was
killed is sent again two minutes later. Rows are removed with the plan's history retention.

A webhook is disabled automatically when at least 20 deliveries in a row have failed over at least
24 hours (`enabled = false`, `last_status = "auto_disabled"`, the reason in `disabled_reason`); re-enable it
with `PUT /api/v1/outgoing-webhooks/{id}` and `{"enabled": true}`.

`workflow.completed`, `workflow.failed` and `workflow.cancelled` are sent by the scheduler, not by the
request that finished or cancelled the workflow: a pass at the end of the 10 second dependency tick claims up to 500 workflows
that ended in the last hour (`workflows.announced_completed_at` records what was announced) and stores
their deliveries in the same transaction. A scheduler that did not run for over an hour loses them, and a
workflow retried within one tick never announces its failure. If the scheduler is stalled (`/health` shows
`"scheduler": false`) nothing is announced and outcomes older than an hour are skipped when it recovers.
`job.deadlettered` is derived from `job.failed`. The `format` of a webhook
(`json`, `slack`, `discord`, `teams`) is rendered at delivery; a chat service that answers `400`
to a delivery usually means the webhook still has the default `json` format.

### Trusted Proxy / Client IP

| Variable | Default | Description |
|----------|---------|-------------|
| `TRUSTED_CLIENT_IP_HEADER` | Unset | Header with the client's address, **required behind a proxy**: `CF-Connecting-IP` behind Cloudflare, `X-Real-IP` behind nginx, Traefik or ingress-nginx. Unset, all clients of a proxy count as one. See [Client IP Resolution](#client-ip-resolution) |
| `TRUSTED_PROXY_HOPS` | `0` | Entries **your own** proxies append to `X-Forwarded-For`, counted from the right. `0` means that header is never consulted |

See [Client IP Resolution](#client-ip-resolution) for why the leftmost `X-Forwarded-For`
entry is not trusted.

### gRPC

| Variable | Default | Description |
|----------|---------|-------------|
| `GRPC_PORT` | `50051` | gRPC server port |

The health and reflection services are always on, and there is no setting for the message size.

### Registration and Plans

| Variable | Default | Description |
|----------|---------|-------------|
| `REGISTRATION_MODE` | `open` | `open`: anyone can `POST /api/v1/organizations`; `closed`: only with `X-Admin-Key` |
| `ADMIN_API_KEY` | Unset | Value of the `X-Admin-Key` header for `/api/v1/admin/*` and for closed-mode organization creation. Not an API key; unset turns the admin API off |
| `DEFAULT_PLAN_TIER` | `free` | Plan of every new organization (public create, email signup, and admin create without `plan_tier`): `free`, `starter`, `pro` or `enterprise`; an unknown value stops the server at startup. Self-hosted organizations are **not** limit-free by default; set `enterprise` for a private install. Backend 0.1.130 and older ignore it |
| `SPOOLED_PLAN_LIMITS_JSON`, `SPOOLED_PLAN_<TIER>_LIMITS_JSON`, `SPOOLED_PLAN_<TIER>_<FIELD>` | Unset | Override what each tier allows (README "Plan Limits via Environment Variables"); `docker-compose.prod.yml` forwards the JSON forms |

The first API key of an organization comes from `POST /api/v1/organizations` (`api_key.key`, shown once). To move an existing organization to another plan:

```bash
curl -X PATCH "http://localhost:8080/api/v1/admin/organizations/$ORG_ID" \
  -H "X-Admin-Key: $ADMIN_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"plan_tier": "enterprise"}'
```

### Email

| Variable | Default | Description |
|----------|---------|-------------|
| `EMAIL_PROVIDER` | `console` | `resend`, `sendgrid`, `postmark` or `smtp`. **Required when `RUST_ENV=production`**: the backend refuses to start with `console` (login codes would only be logged), and an unset or misspelled value resolves to `console` |
| `EMAIL_API_KEY` | Unset | API key of the provider (SMTP uses `SMTP_*`) |
| `SMTP_HOST`, `SMTP_PORT`, `SMTP_USERNAME`, `SMTP_PASSWORD` | Unset, `587`, Unset, Unset | SMTP relay for `EMAIL_PROVIDER=smtp` (STARTTLS on `SMTP_PORT`) |
| `EMAIL_FROM_ADDRESS`, `EMAIL_FROM_NAME` | `noreply@spooled.cloud`, `Spooled Cloud` | Sender of login-code emails |
| `TURNSTILE_SECRET_KEY` | Unset | Cloudflare Turnstile secret; when set, `POST /auth/email/start` requires a valid `turnstile_token` |

### Billing

| Variable | Default | Description |
|----------|---------|-------------|
| `STRIPE_SECRET_KEY` | Unset | Stripe API key; without it checkout answers 503 |
| `STRIPE_BILLING_WEBHOOK_SECRET` | Unset | Signing secret of the billing webhook endpoint |
| `STRIPE_STARTER_PRICE_ID`, `STRIPE_PRO_PRICE_ID` | Unset | Price ids `POST /billing/checkout` sells and the webhook maps back to a plan |
| `FRONTEND_URL` | `https://spooled.cloud` | Website base URL Checkout returns to (`/account/billing?checkout=success\|cancel`) |

### Logging

The server writes JSON log lines to stdout. `JSON_LOGS=false` writes text that is easier to read instead.
`RUST_LOG` sets the level (for example `info,spooled_backend=debug`).

---

## Backup & Disaster Recovery

### Backup Strategy Overview

| Data | Backup Method | Frequency | Retention |
|------|---------------|-----------|-----------|
| PostgreSQL | Logical + PITR | Daily + continuous WAL | 30 days |
| Redis | RDB + AOF | Hourly RDB, continuous AOF | 7 days |
| Configuration | Git + secrets manager | On change | Indefinite |

### PostgreSQL Backup

#### Logical Backup (pg_dump)

```bash
#!/bin/bash
# scripts/backup_database.sh

BACKUP_DIR="/var/backups/spooled"
TIMESTAMP=$(date +%Y%m%d_%H%M%S)
DB_URL="${DATABASE_DIRECT_URL:-postgres://spooled:password@localhost:5432/spooled}"

# Create backup directory
mkdir -p "$BACKUP_DIR"

# Full logical backup (compressed)
pg_dump "$DB_URL" \
  --format=custom \
  --compress=9 \
  --file="$BACKUP_DIR/spooled_$TIMESTAMP.dump"

# Keep only last 30 days
find "$BACKUP_DIR" -name "spooled_*.dump" -mtime +30 -delete

echo "Backup completed: spooled_$TIMESTAMP.dump"
```

Schedule with cron:

```bash
# Daily at 2 AM
0 2 * * * /usr/local/bin/spooled-backup-database.sh >> /var/log/spooled/backup.log 2>&1
```

#### Point-in-Time Recovery (PITR)

For managed PostgreSQL (AWS RDS, Cloud SQL, etc.), enable PITR:

```bash
# AWS RDS - Enable automated backups
aws rds modify-db-instance \
  --db-instance-identifier spooled-db \
  --backup-retention-period 30 \
  --preferred-backup-window "02:00-03:00"
```

For self-hosted PostgreSQL, configure WAL archiving:

```bash
# postgresql.conf
archive_mode = on
archive_command = 'cp %p /var/lib/postgresql/wal_archive/%f'
wal_level = replica
```

#### Restore from Backup

```bash
# Restore from logical backup
pg_restore \
  --dbname="postgres://spooled:password@localhost:5432/spooled" \
  --clean \
  --if-exists \
  /var/backups/spooled/spooled_20241209_020000.dump

# Verify restoration
psql "$DATABASE_URL" -c "SELECT COUNT(*) FROM jobs;"
psql "$DATABASE_URL" -c "SELECT COUNT(*) FROM organizations;"
```

### Redis Backup

#### RDB Snapshots

Redis is configured for persistence in docker-compose:

```yaml
redis:
  command:
    - "redis-server"
    - "--appendonly"
    - "yes"
    - "--appendfsync"
    - "everysec"
```

Manual backup:

```bash
# Trigger RDB snapshot
redis-cli -h localhost BGSAVE

# Copy RDB file
cp /var/lib/redis/dump.rdb /var/backups/redis/dump_$(date +%Y%m%d).rdb
```

#### Restore Redis

```bash
# Stop Redis
docker-compose stop redis

# Replace RDB file
cp /var/backups/redis/dump_20241209.rdb /var/lib/redis/dump.rdb

# Start Redis
docker-compose start redis
```

### Disaster Recovery Procedures

#### Scenario 1: Database Corruption

1. **Stop the application** to prevent further corruption:
   ```bash
   docker-compose stop spooled-backend
   ```

2. **Assess the damage**:
   ```bash
   psql "$DATABASE_URL" -c "SELECT * FROM pg_stat_user_tables;"
   ```

3. **Restore from backup**:
   ```bash
   pg_restore --dbname="$DATABASE_URL" --clean /var/backups/spooled/latest.dump
   ```

4. **Run migrations** to ensure schema is current:
   ```bash
   sqlx migrate run
   ```

5. **Restart application**:
   ```bash
   docker-compose start spooled-backend
   ```

#### Scenario 2: Complete Infrastructure Loss

1. **Provision new infrastructure** (VMs, containers, etc.)

2. **Restore database** from off-site backup

3. **Restore Redis** (or start fresh - cache will rebuild)

4. **Deploy application**:
   ```bash
   docker-compose up -d
   ```

5. **Verify health**:
   ```bash
   curl http://localhost:8080/health
   ```

#### Scenario 3: Redis Failure

Redis is optional - the system degrades gracefully:

1. **Workers switch to fallback polling** (every 5 seconds)
2. **Real-time features disabled** (WebSocket notifications)
3. **Rate limiting uses strict fallback** (10 req/min)

To recover:

```bash
# Restart Redis
docker-compose restart redis

# Workers will automatically reconnect
```

### Recovery Time Objectives (RTO)

| Scenario | Target RTO | Notes |
|----------|------------|-------|
| Redis failure | 0 min | Automatic fallback |
| Single pod failure | 30 sec | Kubernetes restarts |
| Database failover | 5 min | Managed DB automatic |
| Full restore from backup | 30 min | Depends on data size |
| Complete rebuild | 2 hours | Full infrastructure |

### Recovery Point Objectives (RPO)

| Data | RPO | Method |
|------|-----|--------|
| Jobs | 0 | PostgreSQL ACID |
| Job history | 5 min | WAL archiving |
| Configuration | 0 | Git versioned |
| Redis cache | 1 sec | AOF persistence |

### Backup Verification

Test backups monthly:

```bash
#!/bin/bash
# scripts/verify_backup.sh

# Create test database
createdb spooled_test

# Restore latest backup
pg_restore --dbname=spooled_test /var/backups/spooled/latest.dump

# Verify data integrity
psql spooled_test -c "
  SELECT 
    (SELECT COUNT(*) FROM jobs) as jobs,
    (SELECT COUNT(*) FROM organizations) as orgs,
    (SELECT COUNT(*) FROM workers) as workers;
"

# Cleanup
dropdb spooled_test

echo "Backup verification complete"
```

### Alerting for Backup Failures

Add to your monitoring:

```yaml
# prometheus rules
- alert: BackupJobFailed
  expr: time() - backup_last_success_timestamp > 86400 * 2
  for: 1h
  labels:
    severity: critical
  annotations:
    summary: "Database backup has not succeeded in 2 days"
```
