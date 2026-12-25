# Spooled Cloud Deployment Guide

This guide covers deploying Spooled Cloud in various environments.

## Table of Contents

1. [Deployment Options](#deployment-options)
2. [Managed Cloud](#managed-cloud)
3. [Prerequisites](#prerequisites)
4. [Local Development](#local-development)
5. [Docker Deployment](#docker-deployment)
6. [Production host + Portainer](#production-host--portainer)
7. [Kubernetes Deployment](#kubernetes-deployment)
8. [Release and Deployment Evidence Checklist](#release-and-deployment-evidence-checklist)
9. [Production Checklist](#production-checklist)
10. [Monitoring & Observability](#monitoring--observability)
11. [Scaling Guidelines](#scaling-guidelines)
12. [Troubleshooting](#troubleshooting)

---

## Deployment Options

| Option | Best For | Maintenance |
|--------|----------|-------------|
| **Managed Cloud** | Most teams | Zero maintenance |
| **Docker Compose** | Development, small deployments | Basic ops |
| **Kubernetes** | Large scale, air-gapped | Full ops team |
| **Bare Metal** | Maximum control | Expert ops |

---

## Managed Cloud

The easiest way to get started is with the managed service at [spooled.cloud](https://spooled.cloud).

**Benefits:**
- ✓ No infrastructure to manage
- ✓ Automatic scaling and updates
- ✓ Platform monitoring and alerting run by Spooled (there is no tenant-facing Prometheus endpoint or alert-rule feature; the metrics below are for operators who self-host)
- ✓ Security-focused architecture and operational monitoring

**Getting Started:**
1. Sign up at https://spooled.cloud/signup
2. Create an organization and get your API key
3. Start queuing jobs immediately

For teams that need self-hosting (air-gapped, data residency, etc.), continue to the sections below.

---

## Prerequisites

### Required Services

| Service | Version | Purpose |
|---------|---------|---------|
| PostgreSQL | 16+ | Primary database |
| Redis | 7+ | Caching, Pub/Sub, rate limiting |

### Recommended

- PgBouncer (connection pooling for high load)
- Prometheus + Grafana (monitoring)

---

## Local Development

The same path as README "Local Development". To only try Spooled without building it, use `docker compose -f docker-compose.quickstart.yml up -d --wait` instead (README "Try it in 2 minutes").

### 1. Start Dependencies

```bash
# From the spooled-backend repository root
cp .env.example .env
docker compose up -d --wait          # or only: postgres redis pgbouncer

# Verify services
docker compose ps
```

This starts (host ports bind to 127.0.0.1; override with the variable in brackets):
- **PostgreSQL 16** - Primary database (host port 5433, `POSTGRES_HOST_PORT`)
- **PgBouncer** - Connection pooler, transaction mode (host port 6432, `PGBOUNCER_HOST_PORT`)
- **Redis 7** - Cache and Pub/Sub (host port 6379, `REDIS_HOST_PORT`)
- **Prometheus** - Metrics collection (host port 9091, `PROMETHEUS_HOST_PORT`), scraping the backend on the host's `:9090`
- **Grafana** - Dashboards (host port 3000, `GRAFANA_HOST_PORT`, admin/admin) with the "Spooled Backend Overview" dashboard

### 2. Configure Environment

`cp .env.example .env` (step 1) is all the configuration local development needs. `cargo run` reads `.env`; the values that matter:

```env
# Through PgBouncer, and straight to Postgres for migrations
DATABASE_URL=postgres://spooled:spooled_password@localhost:6432/spooled
DATABASE_DIRECT_URL=postgres://spooled:spooled_password@localhost:5433/spooled

# Redis
REDIS_URL=redis://localhost:6379

# Server
HOST=0.0.0.0
PORT=8080
METRICS_PORT=9090
RUST_ENV=development

# Accepted only because RUST_ENV=development; production needs a random value
JWT_SECRET=development-secret-change-in-production

# Login codes are printed to the log
EMAIL_PROVIDER=console
```

If you changed a host port in step 1, change the matching URL.

### 3. Run Migrations

```bash
# Install sqlx-cli if not present
cargo install sqlx-cli --no-default-features --features postgres

# Run migrations
sqlx migrate run
```

The backend also applies pending migrations itself at startup, so `sqlx migrate run` only prepares a database ahead of time. When `DATABASE_DIRECT_URL` is set, the migrations run over that URL (recommended behind PgBouncer, whose timeouts an index build can exceed); otherwise over `DATABASE_URL`. Servers that start together take turns: one applies the migrations, the others wait for it, up to 10 minutes.

**Rolling back.** Since 0.1.119 an older image boots against a database that a newer release already migrated: applied migrations it does not know are ignored, while the checksums of the migrations it does know are still checked. Images before 0.1.119 stop with `migration ... previously applied but is missing`. The older code still has to work on the newer schema, so keep schema changes backward compatible for one release.

Before you roll back to 0.1.133 or older, let the deletion of large queues and organizations finish: `SELECT organization_id, queue_name, requested_at FROM pending_deletions;` must return no row. These versions do not know that table. A queue whose deletion is stored there stays paused with part of its jobs, and an organization stays `deleted` and keeps its slug, until a newer server runs again.

**A server of an older version beside the migrations.** Do not start one while a new release starts for the first time. If it happens (a restart, a crash loop, a rollback begun too early), the new server cancels the start of the older one as soon as it holds up an index build: the older one ends with `canceling statement due to user request` (0.1.134: `terminating connection due to administrator command`), and starts when the migrations are done.

**Writing a migration** (new files in `migrations/`):

1. Never edit a migration that has been applied anywhere: sqlx stores its checksum and the next start fails. Fix forward with a new file.
2. Start the file with `SET LOCAL lock_timeout = '5s';` so it fails fast instead of queueing every other statement behind a long-running transaction. The migration runs in one transaction, so `LOCAL` applies to all of it. A statement that needs `ACCESS EXCLUSIVE` on a busy table (`ALTER TABLE`) keeps readers waiting for as long as it waits itself: give it 500 ms and repeat it with a pause, as `20261225110300_jobs_dependency_mode_check.sql` does.
3. Add foreign keys `NOT VALID`, then run `ALTER TABLE ... VALIDATE CONSTRAINT ...` as a separate statement (ideally a later migration): validation then holds only a `SHARE UPDATE EXCLUSIVE` lock instead of blocking reads and writes of the table during the full scan. Same idea for big indexes: avoid holding `ACCESS EXCLUSIVE` while scanning.
4. `build.rs` tracks the `migrations/` directory, so a new `.sql` file alone triggers a rebuild that embeds it.
5. A new column needs no special care: servers of the version before keep running beside it, because every statement names its columns (`columns!` in `src/models/table_columns.rs`, checked by `tests/added_column_tests.rs`). Changing the type of a column, or dropping one, still needs two releases.

**Upgrading several servers from 0.1.133 or older.** These versions read `SELECT *`, and Postgres refuses a prepared statement whose result columns have changed. Once a newer release has added a column to a table, every server of such a version that is still running answers claims and lists with a 500 (`cached plan must not change result type`) until it is replaced or its connections are an hour old. Either go through the first release after 0.1.133, or replace all servers at once. That release adds columns only to `outgoing_webhook_deliveries`, of which 0.1.133 reads `*` for one call: a retry of a delivery by hand can answer 500 on an old server. PgBouncer keeps such statements for all its clients, the new servers included: after the migration run `RECONNECT;` on its admin console (`psql -p 6432 pgbouncer`). From the next upgrade on neither is needed.

**Indexes of `jobs` for large queues.** One release builds `idx_jobs_ready`, `idx_jobs_due`, `idx_jobs_active`, `idx_jobs_finished` and `idx_jobs_dead`, each with `CREATE INDEX CONCURRENTLY` (about a second per 500,000 jobs; reads and writes go on), and drops `idx_jobs_deadletter`, `idx_jobs_org_pending` and `idx_jobs_org_scheduled`, which they replace. `idx_jobs_claim` stays for servers of the version before. When all servers are upgraded, `SELECT c.relname, i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE c.relname LIKE 'idx_jobs_%' AND NOT i.indisvalid` returns no row, and a claim shows `Index Scan using idx_jobs_ready` in `EXPLAIN`.

**Prometheus 3 and Grafana 12 in the Compose files.** 0.1.135 moves Prometheus from 2.48 to 3.13 and Grafana from 10.2 to 12.4. Both start on the volumes they have, and both convert them: Prometheus 2.48 and Grafana 10.2 cannot be relied on to read them afterwards. If you may want to go back, stop the two services and copy the volumes `prometheus_data` and `grafana_data` first. If you scrape other servers with your own `prometheus.yml`, read the [migration guide of Prometheus](https://prometheus.io/docs/prometheus/latest/migration/); the files of this repository need no change.

#### 0.1.120 checks

Run these after the rollout (all are read-only except the `UPDATE`s in 4 and 5, which are idempotent).

1. **Stripe webhook events.** In the Stripe dashboard the `/api/v1/billing/webhook` endpoint must also
   send `checkout.session.async_payment_succeeded` and `checkout.session.async_payment_failed`.
   A Payment Link names its organization in its metadata only; see "Selling a plan by hand" in
   [Operations](./operations.md).

2. **Stored `custom_limits` the new validator would reject.** These organizations keep working (a
   bad value is ignored, so the plan default applies), but the admin editor answers 400 on their
   next save until the bad key is fixed or reset:
   ```sql
   SELECT id, custom_limits FROM organizations
   WHERE custom_limits IS NOT NULL
     AND CASE jsonb_typeof(custom_limits)
           WHEN 'object' THEN EXISTS (
             SELECT 1 FROM jsonb_each(custom_limits) e
             WHERE e.key NOT IN ('max_jobs_per_day','max_active_jobs','max_queues','max_workers',
                                 'max_api_keys','max_schedules','max_workflows','max_webhooks',
                                 'max_payload_size_bytes','rate_limit_requests_per_second',
                                 'rate_limit_burst','job_retention_days','history_retention_days')
                OR (e.value <> 'null'::jsonb
                    AND (jsonb_typeof(e.value) <> 'number' OR e.value::text !~ '^-?[0-9]+$')))
           WHEN 'null' THEN FALSE
           ELSE TRUE
         END;
   ```

3. **A stored `-1` on a resource cap.** It used to be ignored (plan default) and now means
   unlimited, so this lists the organizations whose limit just went up (a `-1` on one of the
   five settings keys is not valid and is ignored, as before):
   ```sql
   SELECT id, custom_limits FROM organizations WHERE custom_limits::text ~ ':\s*-1\b';
   ```

4. **Re-run the system-key backfill once.** During a rolling deploy an old pod's email login can
   insert an `Email Login` key that is not marked `is_system`; it counts toward the key cap until
   this runs:
   ```sql
   UPDATE api_keys SET is_system = TRUE
   WHERE name = 'Email Login' AND key_prefix IN ('sp_email','sk_email') AND is_system = FALSE;
   ```

5. **Organizations soft-deleted before 0.1.120** still have active schedules and enabled outgoing
   webhooks in the database. Cron and incoming-webhook ingest now skip them, but outgoing webhooks
   are not filtered by `plan_tier`; stop them with:
   ```sql
   UPDATE schedules SET is_active = FALSE
   WHERE is_active AND organization_id IN (SELECT id FROM organizations WHERE plan_tier = 'deleted');
   UPDATE outgoing_webhooks SET enabled = FALSE
   WHERE enabled AND organization_id IN (SELECT id FROM organizations WHERE plan_tier = 'deleted');
   ```

6. **Client IPs: set `TRUSTED_CLIENT_IP_HEADER` before you upgrade from 0.1.133 or older** if the
   backend is behind a proxy. `CF-Connecting-IP` behind Cloudflare (also the bundled `cloudflared`),
   `X-Real-IP` behind nginx, Traefik or ingress-nginx. Older versions read both by default from a
   private network; now nothing is read unless it is named, and all clients of the proxy would share
   one rate limit and one limit on sign-in codes. Setting it is safe with the old version too. See
   [Client IP Resolution](operations.md#client-ip-resolution).

7. **Going back to 0.1.133** needs no change of the structure: the old version starts on it. Forget
   the workers it cannot see, those whose id another organization uses too, or their organizations
   cannot register the id again later:
   ```sql
   DELETE FROM workers WHERE starts_with(id, organization_id || '/');
   ```
   0.1.133 does not send the webhooks that wait in the database. Close them, so that they can be
   retried by hand and a later upgrade does not send them days late:
   ```sql
   DELETE FROM outgoing_webhook_deliveries WHERE webhook_id IS NULL;
   UPDATE outgoing_webhook_deliveries SET status = 'failed', next_attempt_at = NULL
   WHERE next_attempt_at IS NOT NULL;
   ```

8. **Turnstile.** Leave `TURNSTILE_SECRET_KEY` unset until the website and the dashboard both send
   `turnstile_token` to `POST /auth/email/start`.

#### 0.1.121 checks

Run these after the rollout. Everything is read-only; nothing here changes data.

1. **The three concurrent indexes are valid.** The release builds `idx_jobs_claim`,
   `idx_schedule_runs_job_id` and `idx_schedule_runs_schedule_started` with
   `CREATE INDEX CONCURRENTLY`. The builds never block reads or writes, but each one waits for
   transactions that were already open, so startup is slow while a long-lived or
   idle-in-transaction session exists (`SELECT pid, state, xact_start FROM pg_stat_activity WHERE
   xact_start < now() - interval '1 minute'`). With several replicas starting together, a replica
   waiting on the migrator's advisory lock can be chosen as the deadlock victim of the build:
   that pod fails to start once, and on its next start the repair migration (`...100001`,
   `...140001`, `...140101`) rebuilds the `INVALID` index, blocking writes to that table for the
   build (under a second at 130,000 jobs). Let it restart, or roll the first replica alone
   (`kubectl scale deployment/spooled-backend --replicas=1`, wait for it, scale back). Then:
   ```sql
   SELECT c.relname, i.indisvalid
   FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
   WHERE c.relname IN ('idx_jobs_claim', 'idx_schedule_runs_job_id',
                       'idx_schedule_runs_schedule_started');
   ```
   Expect three rows, all `indisvalid = t`. A claim should then show `Index Scan using
   idx_jobs_claim` in `EXPLAIN`.

2. **Cron schedules whose `*/N` day field changed meaning.** A day-of-month or day-of-week field
   that starts with `*` (`*/2` included) is now unrestricted, so a schedule with `*/N` in one day
   field and a restricted value (or another `*/N`) in the other fires when both match instead of
   when either matches. These are the affected schedules (5-field and 6-field expressions):
   ```sql
   WITH s AS (
     SELECT id, organization_id, cron_expression, is_active, next_run_at,
            regexp_split_to_array(btrim(cron_expression), '\s+') AS f
     FROM schedules
   )
   SELECT id, organization_id, cron_expression, is_active, next_run_at
   FROM s
   WHERE (array_length(f, 1) = 5
          AND ((f[3] LIKE '*/%' AND f[5] <> '*') OR (f[5] LIKE '*/%' AND f[3] <> '*')))
      OR (array_length(f, 1) = 6
          AND ((f[4] LIKE '*/%' AND f[6] <> '*') OR (f[6] LIKE '*/%' AND f[4] <> '*')));
   ```
   Each keeps its stored `next_run_at` until it fires once. To move one now, send
   `PUT /schedules/{id}` as that organization with the same `cron_expression`, which recomputes
   the next run.
   Schedules stored with an impossible date (`next_run_at IS NULL` while active) never fired
   and now answer `400` on any cron or timezone change until the expression is fixed:
   `SELECT id, cron_expression FROM schedules WHERE is_active AND next_run_at IS NULL;`

3. **API keys with a misplaced `*` in `queues`.** Only `*` alone and a trailing `prefix.*` are
   valid now. Older keys that hold something else (`orders*`, `*.eu`) were accepted and match no
   queue; they keep working as before (they reach nothing) and fail validation only when their
   queues are edited:
   ```sql
   SELECT id, organization_id, name, queues FROM api_keys
   WHERE EXISTS (SELECT 1 FROM unnest(queues) q
                 WHERE q LIKE '%*%' AND q <> '*' AND q !~ '^[^*]+\.\*$');
   ```

4. **Retention backlog.** The 5-minute sweep now also removes `failed` / `deadletter` jobs,
   `dead_letter_queue` rows, `schedule_runs` and workers offline for over 7 days. The first passes
   work through whatever has piled up, up to 5,000 jobs and 10,000 rows of the other kinds per
   statement per pass, so a large backlog takes hours to clear. Free organizations now keep one
   day of schedule history, Starter seven. To see how much is waiting (lower bounds; the real
   cutoff depends on each organization's plan):
   ```sql
   SELECT count(*) FROM jobs WHERE status IN ('failed', 'deadletter');
   SELECT count(*) FROM dead_letter_queue;
   SELECT count(*) FROM schedule_runs WHERE started_at < now() - interval '1 day';
   SELECT count(*) FROM workers WHERE status = 'offline' AND last_heartbeat < now() - interval '7 days';
   ```
   Deleted rows leave free space inside the tables for reuse; the files shrink only after a
   `VACUUM FULL` or `pg_repack` (see "Autovacuum Tuning" in the operations guide). Cleanup counts
   are logged at `debug`. A failed step of a workflow that still exists is kept until the workflow
   is purged, so a failed workflow stays retryable.

5. **Outgoing webhook drops.** Scrape the four new series (`spooled_outgoing_webhook_deliveries_dropped_total`,
   `spooled_outgoing_webhook_queue_depth`, `spooled_outgoing_webhook_deliveries_in_flight`,
   `spooled_completion_webhooks_dropped_total`) and alert on any increase of a dropped counter, for
   example `increase(spooled_outgoing_webhook_deliveries_dropped_total[15m]) > 0`. A single
   webhook is limited to a quarter of `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES` requests in
   flight (16 at the default 64) and a quarter of the queue (256 of 1,024); raise the setting when
   a healthy, busy endpoint is dropping events.

6. **Realtime clients.** WebSockets now close with `1000` after one hour and `1008` when the token
   expires or the session is logged out; SSE streams end at token expiry and logout. Clients must
   reconnect (the dashboard does). During a rolling deploy the per-organization connection caps
   are briefly doubled, because old replicas count in the old Redis keys and new ones in sorted
   sets; the old `ws_connections:*` and `sse_connections:*` keys expire on their own.

#### 0.1.122 checks

Run these after the rollout. Everything is read-only; nothing here changes data except the optional
step in 2.

1. **The two concurrent indexes are valid.** The release builds `idx_workflows_unannounced_outcome`
   (0.1.135 replaces it with `idx_workflows_unannounced_end`)
   (on `workflows`) and `idx_jobs_org_job_type` (on `jobs`, partial on job types of at most 255
   bytes) with `CREATE INDEX CONCURRENTLY`. As in 0.1.121, the builds never block reads or writes
   but each waits for transactions that were already open, so startup is slow while a long-lived or
   idle-in-transaction session exists, and a replica that waits on the migrator's advisory lock can
   be chosen as the deadlock victim: that pod fails to start once and the repair migration
   (`...100202`, `...120001`) rebuilds the `INVALID` index on its next start, blocking writes to that
   table for the build. The `jobs` index reads every payload once, so the build takes longer the
   bigger `jobs` is (it was about half a second to rebuild at 130,000 jobs of ~3 KB payloads); every
   later insert of a job with a `job_type` also writes one entry. Then:
   ```sql
   SELECT c.relname, i.indisvalid
   FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
   WHERE c.relname IN ('idx_workflows_unannounced_outcome', 'idx_jobs_org_job_type');
   ```
   Expect two rows, both `indisvalid = t` (from 0.1.135 on only `idx_jobs_org_job_type`, or name
   `idx_workflows_unannounced_end` instead). A `job_type` filter should then show an index scan:
   ```sql
   EXPLAIN SELECT id FROM jobs
   WHERE organization_id = '<an organization id>' AND payload->>'job_type' = 'send_email'
     AND octet_length(payload->>'job_type') <= 255
   ORDER BY created_at DESC LIMIT 51;
   ```
   Expect `Index Scan using idx_jobs_org_job_type`. The predicate `octet_length(...) <= 255` must stay
   in the query, or the planner cannot use the partial index.

2. **The worker counter trigger is a deferred constraint trigger.** Migration `20261014110000`
   creates it and adds `workers.jobs_processed` / `jobs_failed`. It takes `SHARE ROW EXCLUSIVE` on
   `jobs` (it waits for writers in flight and blocks new ones while held) and then `ACCESS
   EXCLUSIVE` on the small `workers` table, both under a 5 second `lock_timeout`: on a very busy
   `jobs` table the start can fail once on the timeout and succeed on the next. Verify:
   ```sql
   SELECT tgname, tgenabled, tgdeferrable, tginitdeferred, tgconstraint <> 0 AS constraint_trigger
   FROM pg_trigger
   WHERE tgrelid = 'jobs'::regclass AND tgname = 'trigger_count_worker_job_outcome';
   ```
   Expect one row: `tgenabled` `O`, and `tgdeferrable`, `tginitdeferred` and `constraint_trigger`
   all `t`. If `tginitdeferred` is `f` the trigger is the immediate draft, which could deadlock a
   worker completing a job and a `dependency_mode = 'any'` dependent it was running at the same
   instant. A database (a staging stack, a developer machine) that applied a pre-release build of
   `20261014110000` stops at startup with a checksum mismatch, because the file was changed before
   release. The migration is idempotent (it drops the trigger and creates it again, and the columns
   are `IF NOT EXISTS`), so for such a database forget the old record and restart:
   `DELETE FROM _sqlx_migrations WHERE version = 20261014110000;`. Only a database that ran an
   unreleased build is affected.
   Counters start at 0 and there is no backfill, so a worker that has been busy for weeks shows 0
   until its next outcome.

3. **Outgoing webhooks and the new events.** Existing webhooks are untouched (`format` is `json`,
   the stored events are a subset of the new CHECK). To use the new events, `PUT` the webhook's
   `events`. Workflow outcome events only cover workflows that end after the upgrade; everything
   that ended earlier, and everything that ended while no scheduler ran for over an hour, is never
   announced (see the webhooks guide). Watch
   `increase(spooled_outgoing_webhook_deliveries_dropped_total[15m]) > 0` as for 0.1.121: a
   dead-lettering now queues a second event (`job.deadlettered`) next to `job.failed` for a webhook
   that subscribes to both.

4. **Job list timeouts.** `GET /jobs` and `GET /jobs/dlq` stop after
   `DATABASE_LIST_STATEMENT_TIMEOUT_MS` (5000 by default; `docker-compose.prod.yml` forwards it, a
   blank value means the default, `0` stops the server from starting) and answer `400
   QUERY_TIMEOUT`. Grep the logs for `Job list stopped by the list statement timeout` in the first
   days; a caller that hits it needs a narrower filter, not a retry. Behind a transaction-mode
   PgBouncer nothing changes: the timeout is set with `SET LOCAL` inside the list's own transaction.

5. **Rate-limit headers and proxies.** Authenticated responses now carry `X-RateLimit-*` and the CORS
   layer exposes them with `Retry-After`, `X-Request-Id` and `X-Has-More`. Make sure a proxy or CDN in
   front neither strips those response headers nor rewrites `Access-Control-Expose-Headers`.
   `X-RateLimit-Reset` is a Unix time in seconds; `Retry-After` is the wait.

6. **Rolling back to 0.1.121** is safe: the old image boots against the new schema, the new columns
   and indexes go unused, the widened event CHECK is a superset, and the counter trigger keeps
   counting from the database side. Webhooks subscribed to the new events then receive none of them,
   and a `PUT` that resends such an event answers `400` until 0.1.122 is back.

7. **CI.** The new `openapi-drift` job needs `python3` on the runner (ubuntu-latest has it). A fork
   that removes or renames a route must change `docs/openapi.yaml` in the same commit, or run
   `python3 scripts/check_openapi_drift.py` to see what differs.

### 4. Start the Server

```bash
# Development mode with hot reload
cargo watch -x run

# Or standard run
cargo run
```

### 5. Verify

```bash
curl http://localhost:8080/health
# {"status":"healthy","database":true,"cache":true,"grpc":true,"scheduler":true}
# HTTP 503 (same body) while the database is down; Redis down stays 200 with
# "cache":false and "status":"degraded".

# Public /health intentionally omits the version. Verify a rollout through the
# authenticated GET /api/v1/dashboard response (system.version and uptime_seconds).
```

---

## Docker Deployment

### Build the Image

```bash
cd spooled-backend

# Build production image
docker build -t spooled-backend:latest .

# Or with the selected release tag
docker build -t spooled-backend:${RELEASE_TAG} .
```

### Run with Docker

Ports: `8080` REST API, `9090` Prometheus metrics, `50051` gRPC. The database and Redis URLs must be reachable from inside the container (not `localhost`). Generate secrets with `openssl rand -hex`: `JWT_SECRET` needs 32+ characters and must not contain words such as `secret`, `test` or `password`, and production refuses `EMAIL_PROVIDER=console`.

```bash
docker run -d \
  --name spooled-backend \
  -p 8080:8080 \
  -p 9090:9090 \
  -p 50051:50051 \
  -e DATABASE_URL="postgres://spooled:REPLACE_DB_PASSWORD@db.example.internal:5432/spooled" \
  -e REDIS_URL="redis://redis.example.internal:6379" \
  -e JWT_SECRET="$(openssl rand -hex 32)" \
  -e RUST_ENV="production" \
  -e EMAIL_PROVIDER="resend" \
  -e EMAIL_API_KEY="REPLACE_WITH_RESEND_KEY" \
  -e EMAIL_FROM_ADDRESS="noreply@example.com" \
  -e DEFAULT_PLAN_TIER="enterprise" \
  ghcr.io/spooled-cloud/spooled-backend:latest
```

`DEFAULT_PLAN_TIER=enterprise` puts every new organization on the unlimited plan, which suits a private install (the default is `free`; backend images up to 0.1.130 ignore the setting, see README "Lifting plan limits"). A `JWT_SECRET` generated inline like this changes on every `docker run`, which signs out existing sessions; keep it in your secret store instead.

**Ports:**

| Port | Protocol | Description |
|------|----------|-------------|
| 8080 | HTTP/1.1 | REST API, WebSocket, SSE |
| 9090 | HTTP/1.1 | Prometheus metrics |
| 50051 | HTTP/2 | gRPC API (Protobuf) |

### Docker Compose (Full Stack)

Use the repository's [`docker-compose.prod.yml`](../../docker-compose.prod.yml): backend, PostgreSQL, Redis, generated gRPC TLS, optional Prometheus, Grafana and Cloudflare Tunnel. The complete `.env` and commands are in README "Self-Hosting with Docker Compose". In short:

```bash
curl -O https://raw.githubusercontent.com/spooled-cloud/spooled-backend/main/docker-compose.prod.yml
cat > .env << EOF
POSTGRES_PASSWORD=$(openssl rand -hex 16)
JWT_SECRET=$(openssl rand -hex 32)
RUST_ENV=production
EMAIL_PROVIDER=smtp
SMTP_HOST=smtp.example.com
SMTP_PORT=587
SMTP_USERNAME=replace-with-smtp-user
SMTP_PASSWORD=replace-with-smtp-password
EMAIL_FROM_ADDRESS=noreply@example.com
DEFAULT_PLAN_TIER=enterprise
ADMIN_API_KEY=$(openssl rand -hex 32)
EOF
docker compose -f docker-compose.prod.yml up -d --wait db redis backend
curl http://localhost:8080/health
```

| Variable | Required | Notes |
|----------|----------|-------|
| `POSTGRES_PASSWORD` | yes | Hex (`openssl rand -hex 16`); base64 can contain `/`, which breaks `DATABASE_URL`. Compose stops with an error when it is unset |
| `JWT_SECRET` | yes | 32+ random characters (`openssl rand -hex 32`); weak values are refused at startup |
| `RUST_ENV` | defaults to `production` | |
| `EMAIL_PROVIDER` | yes in production | `smtp` (`SMTP_HOST`, `SMTP_PORT` 587 STARTTLS, `SMTP_USERNAME`, `SMTP_PASSWORD`) or `resend`/`sendgrid`/`postmark` (`EMAIL_API_KEY`) |
| `DEFAULT_PLAN_TIER` | no (`free`) | Plan of new organizations; `enterprise` for a private install |
| `ADMIN_API_KEY` | no | `X-Admin-Key` for `/api/v1/admin/*` (e.g. `PATCH /api/v1/admin/organizations/{id}` `{"plan_tier":"enterprise"}`) |
| `SPOOLED_BIND_ADDRESS`, `SPOOLED_HTTP_PORT`, `SPOOLED_GRPC_PORT`, `POSTGRES_HOST_PORT` | no | Host publishing: `127.0.0.1`, `8080`, `50051` (gRPC TLS, `grpcurl -insecure`), `5432` (Postgres, loopback only) |
| `CLOUDFLARE_TUNNEL_TOKEN` | only for `cloudflared` | Without it, start the services you need by name as above |

Do not copy `.env.example` for this file: it is the local development configuration (`RUST_ENV=development`, no `POSTGRES_PASSWORD`).

---

## Production host + Portainer

Preferred rollout for many operators: Portainer Git **Pull and redeploy** with compose project / stack name `spooled-backend` and image **`:latest`** (compose default).

Canonical public guide:

→ **[production-host-portainer.md](./production-host-portainer.md)**

Summary:

| Item | Value |
|------|--------|
| Compose project / stack name | `spooled-backend` |
| Preferred UI action | Portainer **Pull and redeploy** |
| Image | `ghcr.io/spooled-cloud/spooled-backend:latest` |

**Isolation:** use a dedicated Compose project; never `down -v` unless you intend to wipe volumes; do not stop unrelated stacks on a shared Docker host.

### Zero-touch init (self-host / Portainer / single-file)

`docker-compose.prod.yml` is designed so newcomers do not run manual init containers:

| Concern | What happens on `up` |
|---------|----------------------|
| gRPC origin TLS | `grpc-tls-init` writes/renews certs into volume `grpc_tls`, then stays **healthy** (not Exited 0). CI uses `GRPC_TLS_INIT_ONCE=1` for a one-shot exit. |
| Prometheus | Service writes scrape config to `/tmp/prometheus.yml` (with `METRICS_TOKEN` as a bearer credential when it is set) then starts Prometheus. Alert rules come from `./docker/prometheus`, mounted read-only; run the stack from a checkout to get them. |
| Grafana | Service writes Prometheus datasource provisioning under its data volume then starts Grafana. |

No bind-mount of repo `deploy/` paths is required. A raw `curl` of the compose file + `.env` is enough; the stack then runs without Prometheus alert rules (the missing rules directory is not an error). Full Git clones also get the alert rules and Grafana assets under `docker/prometheus` and `docker/grafana`.

Set `EMAIL_PROVIDER` (and `EMAIL_API_KEY`, or `SMTP_*` for `smtp`) in the stack environment: the backend refuses to start with the compose default `console` when `RUST_ENV=production`. Self-hosted organizations are not limit-free by default: set `DEFAULT_PLAN_TIER=enterprise` for a private install, or move organizations with `ADMIN_API_KEY` and `PATCH /api/v1/admin/organizations/{id}`. The backend container has `stop_grace_period: 40s` so the 30 s shutdown drain is not cut by Docker's 10 s default.

---

## Kubernetes Deployment

### Prerequisites

- Kubernetes cluster (1.25+)
- kubectl configured
- Helm 3 (optional, for dependencies)

### 1. Create Namespace

```bash
kubectl create namespace spooled
```

### 2. Create Secrets

The production overlay prefixes every name with `prod-`, so PgBouncer and Redis are `prod-pgbouncer:5432` and `prod-redis:6379`. PostgreSQL is not part of the manifests; `pgbouncer-secrets` points PgBouncer at it (see `k8s/base/secrets.yaml.template` for every key).

```bash
kubectl create secret generic spooled-secrets \
  --namespace spooled \
  --from-literal=database-url='postgres://spooled:REPLACE_DB_PASSWORD@prod-pgbouncer:5432/spooled' \
  --from-literal=database-direct-url='postgres://spooled:REPLACE_DB_PASSWORD@REPLACE_POSTGRES_HOST:5432/spooled' \
  --from-literal=redis-url='redis://prod-redis:6379' \
  --from-literal=jwt-secret="$(openssl rand -hex 32)" \
  --from-literal=email-api-key='REPLACE_WITH_EMAIL_PROVIDER_KEY'
# Optional keys: admin-api-key, metrics-token, turnstile-secret-key,
# smtp-username, smtp-password and the stripe-* keys.

kubectl create secret generic pgbouncer-secrets \
  --namespace spooled \
  --from-literal=POSTGRESQL_HOST='REPLACE_POSTGRES_HOST' \
  --from-literal=POSTGRESQL_PORT='5432' \
  --from-literal=POSTGRESQL_DATABASE='spooled' \
  --from-literal=POSTGRESQL_USERNAME='spooled' \
  --from-literal=POSTGRESQL_PASSWORD='REPLACE_DB_PASSWORD'
```

Then review `k8s/overlays/production/kustomization.yaml`: `EMAIL_PROVIDER` and `EMAIL_FROM_ADDRESS` (required with `RUST_ENV=production`; the overlay uses `resend` with `email-api-key`), `DEFAULT_PLAN_TIER`, the ingress host and the image tag. `kubectl kustomize k8s/overlays/production` renders it without a cluster.

### 3. Deploy with Kustomize

The current manifests keep `app.kubernetes.io/version` out of workload selectors so future version changes can roll out in place. Releases before `v0.1.97` used `commonLabels`, which placed version `1.0.0` in immutable Deployment selectors. Before upgrading a cluster originally created from those manifests, inspect the live selector:

```bash
kubectl get deployment prod-spooled-backend \
  --namespace spooled \
  --output jsonpath='{.spec.selector.matchLabels.app\.kubernetes\.io/version}{"\n"}'
```

The development overlay is a separate set in the namespace `spooled-dev`: create that namespace and the two secrets there, with the hosts `dev-pgbouncer` and `dev-redis`. It runs with `RUST_ENV=development`, so login codes are printed to the log.

Every entry of the `spooled-config` ConfigMap reaches the server. It trusts the `X-Real-IP` header that the nginx ingress sets (`TRUSTED_CLIENT_IP_HEADER`); change that if something else is in front of the pods.

If this prints `1.0.0`, a normal apply will fail because Kubernetes cannot remove an immutable selector. Record the current rollback manifest/image, schedule the brief backend interruption, then recreate only that Deployment before applying the complete overlay:

```bash
kubectl delete deployment prod-spooled-backend --namespace spooled
kubectl apply -k k8s/overlays/production
kubectl rollout status deployment/prod-spooled-backend --namespace spooled
```

Do not delete PostgreSQL, Redis, Services, Secrets, ConfigMaps, or persistent volumes for this migration. Clusters whose live Deployment selector has no version label can use an ordinary apply:

```bash
# Development
kubectl apply -k k8s/overlays/development

# Production
kubectl apply -k k8s/overlays/production
```

### 4. Verify Deployment

```bash
# Check pods
kubectl get pods -n spooled

# Check services
kubectl get svc -n spooled

# View logs
kubectl logs -f deployment/prod-spooled-backend -n spooled

# Port forward for testing
kubectl port-forward svc/prod-spooled-backend 8080:80 -n spooled
```

### Helm Chart (External Dependencies)

```bash
# PostgreSQL
helm install postgres bitnami/postgresql \
  --namespace spooled \
  --set auth.postgresPassword=your-password \
  --set auth.database=spooled

# Redis
helm install redis bitnami/redis \
  --namespace spooled \
  --set auth.enabled=false
```

---

## Release and Deployment Evidence Checklist

This checklist is advisory evidence tracking: an operator may mark an item `N/A` or record an exception, owner, and reason without treating the checklist itself as release authorization. A mismatch among version values that describe the **same artifact**, however, is a release error and must be corrected before publishing that artifact.

### Select and synchronize the release

- [ ] Record `RELEASE_VERSION`, `RELEASE_TAG=v${RELEASE_VERSION}`, the intended branch, and the release commit.
- [ ] Confirm the tag is unused locally and on `origin`, and that the release commit is clean and synced.
- [ ] Set `[package].version` in `Cargo.toml`; this is the authoritative source version and supplies Rust's compile-time `CARGO_PKG_VERSION`.
- [ ] Regenerate or update the root `spooled-backend` package entry in `Cargo.lock` so its version exactly matches `Cargo.toml`.
- [ ] Add the matching release entry to `CHANGELOG.md`.
- [ ] Update the version-bearing `app.kubernetes.io/version` label in `k8s/base/kustomization.yaml` when it is intended to identify this release.
- [ ] Search deployment and user documentation for stale hard-coded release/image examples.
- [ ] Confirm the tag without its `v` prefix, `Cargo.toml`, and the root `Cargo.lock` package version are identical. The tag workflow enforces this for tag builds before publishing images.

### Validate the release commit

- [ ] Run the repository's format, build, test, Clippy, and security-audit checks, recording commands and CI run URLs.
- [ ] Render the production Kustomize overlay and confirm it selects `ghcr.io/spooled-cloud/spooled-backend` with the intended immutable release tag or digest.
- [ ] Inspect the live Deployment selector before applying. If it still contains legacy `app.kubernetes.io/version=1.0.0`, use the documented one-time controlled Deployment recreation; an ordinary apply cannot mutate that selector.
- [ ] Confirm no secrets, populated `.env` files, or local generated artifacts are staged.
- [ ] Record any advisory-check exception with its owner and rationale. Do not waive a same-artifact version mismatch.

### Publish and identify the artifact

- [ ] Create the tag on the validated release commit and confirm `git rev-parse "${RELEASE_TAG}^{}"` equals that commit.
- [ ] Record the tag workflow run and confirm the expected amd64/arm64 images and multi-architecture manifest exist.
- [ ] Record the immutable GHCR digest for `ghcr.io/spooled-cloud/spooled-backend:${RELEASE_TAG}`. Do not use `latest` as release identity.
- [ ] Confirm the GitHub Release, Git tag, image tag, image digest, and source commit describe the same artifact.

### Deploy separately

- [ ] Record the environment, operator/provider deployment ID, start time, selected immutable tag or digest, and previous rollback digest.
- [ ] Confirm publication did not get mistaken for deployment: a Git tag, GitHub Release, or GHCR image does not prove a host was updated.
- [ ] Verify rollout status and deployment history in the actual target environment.

### Verify production

- [ ] Confirm deployment/provider provenance resolves to the intended GHCR digest and source commit.
- [ ] Check public `/health`, `/health/live`, and `/health/ready` for service health only; these endpoints do not prove the running release version.
- [ ] Using an isolated authorized API key, call authenticated `GET /api/v1/dashboard` and require `system.version == RELEASE_VERSION`.
- [ ] Require fresh/small `system.uptime_seconds` after a rollout; mature uptime can indicate that the old process is still serving.
- [ ] Record the observation time and keep source, tag, artifact, deployment, and live-production evidence as separate facts.
- [ ] Recheck REST, realtime, and gRPC paths relevant to the release; record any externally blocked path rather than claiming it passed.

### Close out

- [ ] Exercise or verify the rollback target and instructions.
- [ ] Update dated operational-boundary documentation only from recorded evidence.
- [ ] Preserve unresolved checks as explicit exceptions; never convert an unverified item into a production claim.

## Production Checklist

### Security

- [ ] Change `JWT_SECRET` from default
- [ ] Use strong database passwords
- [ ] Enable TLS/HTTPS (via ingress or load balancer)
- [ ] Enable gRPC TLS (required for Cloudflare Tunnel HTTPS origin)
- [ ] Configure network policies
- [ ] Set up proper RBAC
- [ ] Enable audit logging
- [ ] Review and restrict CORS settings

### gRPC TLS (Cloudflare Tunnel)

Cloudflare Tunnel requires HTTPS for HTTP/2 connections (which gRPC uses). You **cannot** use plaintext HTTP for gRPC through Cloudflare Tunnel.

#### Required Configuration

1. **Docker Compose**: Enable TLS (default in `docker-compose.prod.yml`):
   ```yaml
   environment:
     GRPC_TLS_ENABLED: "true"
   ```

2. **Cloudflare Tunnel Config**:
   - **Service Type**: `HTTPS`
   - **URL**: `backend:50051`
   - **Settings**:
     - [x] HTTP2 Connection
     - [x] No TLS Verify (required for self-signed certs)

3. **Certificates**: Do **not** upload PEMs. Production Compose generates a private self-signed origin cert into the `grpc_tls` Docker volume on first start and renews it when fewer than 30 days remain. The helper container stays Up/healthy afterward (set `GRPC_TLS_INIT_ONCE=1` only for CI one-shot checks).

#### Local Development (without Cloudflare)

For local development without a tunnel, you can disable TLS:
- `GRPC_TLS_ENABLED=false` 
- Connect directly to `localhost:50051` with insecure credentials

### Database

- [ ] Enable connection pooling (PgBouncer) - included in docker-compose
- [ ] Configure appropriate `max_connections` (200 default)
- [ ] Set up automated backups
- [ ] Enable SSL connections
- [ ] Configure appropriate timeouts
- [ ] Review autovacuum settings (migration 20241209000005 tunes high-churn tables)

### Redis

- [ ] Enable persistence (AOF/RDB)
- [ ] Configure maxmemory policy
- [ ] Set up Redis Sentinel or Cluster for HA

### Application

- [ ] Set `RUST_ENV=production`
- [ ] Configure appropriate rate limits
- [ ] Set reasonable timeout values
- [ ] Enable compression
- [ ] Configure log level (info or warn)

### Infrastructure

- [ ] Set up horizontal pod autoscaling
- [ ] Configure pod disruption budgets
- [ ] Set resource limits and requests
- [ ] Configure health check endpoints
- [ ] Set up monitoring and alerting

---

## Monitoring & Observability

### Prometheus Metrics

Metrics are exposed at `/metrics` (default port 9090).

Key metrics to monitor:

```
# Queue Health
spooled_jobs_pending          # Jobs waiting to be processed
spooled_jobs_processing       # Jobs currently being processed
spooled_job_max_age_seconds   # Oldest pending job age (CRITICAL!)

# Throughput
spooled_jobs_enqueued_total   # Total jobs enqueued
spooled_jobs_completed_total  # Total jobs completed
spooled_jobs_failed_total     # Total jobs failed

# Workers
spooled_workers_active        # Active workers
spooled_workers_healthy       # Healthy workers

# API
spooled_api_requests_total    # Total API requests {method,route,status}
spooled_api_request_duration_seconds  # Request latency histogram {method,route}
spooled_database_connections_active   # Pool connections in use (with ..._max = pool size)

# Outgoing webhooks (sampled on every scrape)
spooled_outgoing_webhook_deliveries_dropped_total  # Events that were not stored (alert on any increase)
spooled_outgoing_webhook_queue_depth               # Events and deliveries queued
spooled_outgoing_webhook_deliveries_in_flight      # Requests in flight
spooled_completion_webhooks_dropped_total          # Per-job completion webhooks dropped
```

### Grafana Dashboard

**Production Compose** (`docker-compose.prod.yml`) auto-provisions a Prometheus datasource on Grafana start (self-bootstrap; no init container).

**Local/dev Compose** can mount richer dashboards from the repo:

```bash
# Dashboard JSON (local/dev assets):
docker/grafana/dashboards/spooled-overview.json
```

Access Grafana at http://localhost:3000 (admin/admin by default — change in production).

### Alerting Rules

Alert rules are pre-configured in `docker/prometheus/spooled-rules.yml`:

| Alert | Condition | Severity |
|-------|-----------|----------|
| `JobQueueBacklog` | Oldest job > 5 minutes | Warning |
| `JobQueueBacklogCritical` | Oldest job > 15 minutes | Critical |
| `HighJobFailureRate` | Failure rate > 10% | Warning |
| `CriticalJobFailureRate` | Failure rate > 25% | Critical |
| `NoHealthyWorkers` | No healthy workers | Critical |
| `HighAPILatency` | p99 > 1 second | Warning |
| `JobsDeadlettered` | > 5 DLQ jobs in 15 min | Warning |

To enable alerting, configure Alertmanager in `docker/prometheus/prometheus.yml`.

---

## Scaling Guidelines

### Horizontal Scaling

The backend is stateless and scales horizontally:

```yaml
# Kubernetes HPA
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
spec:
  minReplicas: 2
  maxReplicas: 20
  metrics:
    - type: Resource
      resource:
        name: cpu
        target:
          type: Utilization
          averageUtilization: 70
    - type: Resource
      resource:
        name: memory
        target:
          type: Utilization
          averageUtilization: 80
```

### Database Scaling

| Load Level | Recommendation |
|------------|----------------|
| < 1K req/s | Single PostgreSQL instance |
| 1K-10K req/s | PostgreSQL with PgBouncer |
| > 10K req/s | Read replicas + connection pooling |

### Redis Scaling

| Load Level | Recommendation |
|------------|----------------|
| < 10K ops/s | Single Redis instance |
| 10K-100K ops/s | Redis Sentinel (HA) |
| > 100K ops/s | Redis Cluster |

### Resource Guidelines

```yaml
# Starter (< 100 req/s)
resources:
  requests:
    memory: "256Mi"
    cpu: "250m"
  limits:
    memory: "512Mi"
    cpu: "500m"

# Medium (100-1000 req/s)
resources:
  requests:
    memory: "512Mi"
    cpu: "500m"
  limits:
    memory: "1Gi"
    cpu: "1000m"

# Large (> 1000 req/s)
resources:
  requests:
    memory: "1Gi"
    cpu: "1000m"
  limits:
    memory: "2Gi"
    cpu: "2000m"
```

---

## Troubleshooting

### Common Issues

#### 1. Database Connection Errors

```
Error: Failed to connect to database
```

**Solutions:**
- Verify `DATABASE_URL` is correct
- Check network connectivity to database
- Ensure database is accepting connections
- Check connection pool settings

#### 2. Redis Connection Errors

```
Error: Redis unavailable, running without cache
```

**Solutions:**
- Verify `REDIS_URL` is correct
- Check Redis is running
- Note: Application will run without Redis (degraded mode)

#### 3. High Memory Usage

**Solutions:**
- Check for job payload size limits
- Review connection pool settings
- Enable memory limits in Kubernetes

#### 4. Slow Job Processing

**Indicators:**
- High `spooled_job_max_age_seconds`
- Growing `spooled_jobs_pending`

**Solutions:**
- Add more workers
- Check worker health
- Review job timeout settings
- Check for database bottlenecks

#### 5. Authentication Failures

```
Error: Invalid API key
```

**Solutions:**
- Verify API key format
- Check key hasn't expired
- Ensure key is active in database

### Useful Commands

```bash
# Check pod status
kubectl describe pod <pod-name> -n spooled

# View recent production logs
kubectl logs --tail=100 -f deployment/prod-spooled-backend -n spooled

# Execute into a production backend container
kubectl exec -it deployment/prod-spooled-backend -n spooled -- /bin/sh

# Check database connectivity
kubectl run pg-test --rm -it --image=postgres:16 -- psql $DATABASE_URL

# Check Redis connectivity
kubectl run redis-test --rm -it --image=redis:7 -- redis-cli -u $REDIS_URL ping
```

---

## Support

- GitHub Issues: https://github.com/spooled-cloud/spooled-backend/issues
- Documentation: https://spooled.cloud/docs/
- Email: support@spooled.cloud
