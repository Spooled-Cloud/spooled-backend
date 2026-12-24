# Spooled Cloud Architecture Guide

This document provides a comprehensive overview of the Spooled Cloud backend architecture.

## Table of Contents

1. [System Overview](#system-overview)
2. [Core Components](#core-components)
3. [Data Flow](#data-flow)
4. [Database Design](#database-design)
5. [API Design](#api-design)
6. [Security Model](#security-model)
7. [Scalability Patterns](#scalability-patterns)

---

## System Overview

```
┌─────────────────────────────────────────────────────────────────────────┐
│                           Spooled Cloud                                  │
├─────────────────────────────────────────────────────────────────────────┤
│                                                                          │
│  ┌─────────────┐    ┌─────────────┐    ┌─────────────┐                  │
│  │ Producers   │    │  Ingestion  │    │   Workers   │                  │
│  │ (REST/SDK)  │    │ (webhooks*) │    │  (gRPC/REST)│                  │
│  └──────┬──────┘    └──────┬──────┘    └──────┬──────┘                  │
│         │                  │                  │                          │
│         ▼                  ▼                  ▼                          │
│  ┌─────────────────────────────────────────────────────┐                │
│  │                    API Gateway                       │                │
│  │  (Axum - Rate Limit, Auth, Validation, Versioning)  │                │
│  └───────────────────────┬─────────────────────────────┘                │
│                          │                                               │
│         ┌────────────────┼────────────────┐                             │
│         ▼                ▼                ▼                             │
│  ┌────────────┐   ┌────────────┐   ┌────────────┐                       │
│  │   Queue    │   │  Worker    │   │  Webhook   │                       │
│  │  Manager   │   │  Manager   │   │  Handler   │                       │
│  └─────┬──────┘   └─────┬──────┘   └─────┬──────┘                       │
│        │                │                │                               │
│        └────────────────┴────────────────┘                              │
│                         │                                                │
│  ┌──────────────────────┴──────────────────────┐                        │
│  │              Background Scheduler            │                        │
│  │  (Lease Recovery, Cron, Cleanup, Metrics)   │                        │
│  └──────────────────────┬──────────────────────┘                        │
│                         │                                                │
│         ┌───────────────┴───────────────┐                               │
│         ▼                               ▼                               │
│  ┌─────────────┐                 ┌─────────────┐                        │
│  │ PostgreSQL  │                 │    Redis    │                        │
│  │  (Primary)  │                 │   (Cache)   │                        │
│  └─────────────┘                 └─────────────┘                        │
│                                                                          │
└─────────────────────────────────────────────────────────────────────────┘
```

`*` Webhook ingestion is optional — jobs can always be enqueued directly via the REST/gRPC APIs.

---

## Core Components

### 1. API Layer (`src/api/`)

The API layer handles all incoming HTTP/WebSocket requests.

```
src/api/
├── mod.rs           # Router setup, middleware chain
├── pagination.rs    # Cursor-based pagination
├── handlers/
│   ├── auth.rs      # JWT authentication
│   ├── jobs.rs      # Job CRUD, bulk ops
│   ├── queues.rs    # Queue configuration
│   ├── workers.rs   # Worker management
│   ├── webhooks.rs  # Webhook ingestion
│   ├── workflows.rs # DAG workflows
│   ├── schedules.rs # Cron scheduling
│   ├── realtime.rs  # WebSocket/SSE
│   └── health.rs    # Health checks
└── middleware/
    ├── auth.rs      # API key validation
    ├── rate_limit.rs# Redis-based rate limiting
    ├── validation.rs# Request validation
    ├── versioning.rs# API version headers
    └── security.rs  # Security headers
```

#### Request Flow

```
Request → Rate Limit → Auth → Validation → Handler → Response
                                              │
                                              ▼
                              ┌───────────────────────┐
                              │ Database/Cache Layer  │
                              └───────────────────────┘
```

### 2. Queue Manager (`src/queue/`)

Core job queue logic with guaranteed delivery.

**Key Features:**
- `FOR UPDATE SKIP LOCKED for safe concurrent job claiming
- Exponential backoff retry logic
- Dead-letter queue for failed jobs
- Lease-based job ownership

```rust
// Dequeue Algorithm
1. BEGIN TRANSACTION
2. SELECT job FROM jobs 
   WHERE status = 'pending' 
   AND (scheduled_at IS NULL OR scheduled_at <= NOW())
   ORDER BY priority DESC, created_at ASC
   LIMIT 1
   FOR UPDATE SKIP LOCKED
3. UPDATE job SET status = 'processing', lease_expires_at = NOW() + lease_duration
4. COMMIT
5. Return job to worker
```

### 3. Worker registry (`src/api/handlers/workers.rs`, `src/grpc/services/worker_service.rs`)

Manages worker lifecycle and job distribution.

**Worker States:**
```
┌──────────┐     ┌──────────┐     ┌──────────┐
│ Offline  │────▶│ Healthy  │────▶│ Degraded │
└──────────┘     └────┬─────┘     └────┬─────┘
      ▲               │                │
      │               ▼                │
      │         ┌──────────┐          │
      └─────────│ Offline  │◀─────────┘
                └──────────┘
```

**Heartbeat Protocol:**
- Workers send heartbeat every 10 seconds
- Miss 2+ heartbeats → Degraded
- Miss 5+ heartbeats → Offline
- Jobs from offline workers are recovered

### 4. Scheduler (`src/scheduler/`)

Background task runner for maintenance operations.

| Task | Interval | Purpose |
|------|----------|---------|
| Activate scheduled jobs | 1s | Move scheduled→pending, in batches. A claim also takes a due job itself when no other job waits in the queue |
| Process cron schedules | 1s | Create jobs from cron, until nothing is due: one schedule of every organization in turn, four side by side. Beside the other tasks, as is the update of the metrics |
| Recover expired leases | 10s | Handle worker failures; jobs out of retries are dead-lettered and announced (`job.failed` webhook, realtime events) |
| Update metrics | 15s | Refresh Prometheus gauges |
| Update job dependencies | 10s | Unblock child jobs when parents complete |
| Cleanup stale workers | 5m | Mark offline workers; dead-letter their exhausted jobs (announced like a reported failure) |
| Data retention | 5m | Delete old jobs (including failed and dead-lettered ones), DLQ entries, workflows, schedule runs, history and workers offline for over 7 days, in bounded batches, beside the other tasks |
| Unfinished deletions | 30s | Carry on with the deletion of a large queue or organization whose server stopped |

### 5. Webhook Handler (`src/webhook/`)

Handles incoming and outgoing webhooks.

**Incoming (Ingestion):**
```
GitHub/Stripe/Custom → Signature Verify → Create Job → Queue
```

**Outgoing (Delivery):**
```
Job Complete → Webhook URL → Retry (exp backoff) → Record Result
```

### 6. gRPC Service (`src/grpc/`)

High-performance worker communication using **real gRPC** (HTTP/2 + Protobuf) via [tonic](https://github.com/hyperium/tonic).

```
src/grpc/
├── mod.rs           # Module exports, constants, validation
├── server.rs        # Tonic server bootstrap (health, reflection)
├── auth.rs          # API key interceptor (bcrypt validation)
├── convert.rs       # Protobuf ↔ DB model conversions
└── services/
    ├── queue_service.rs   # QueueService implementation
    └── worker_service.rs  # WorkerService implementation
```

**Proto Definitions** (`proto/spooled.proto`):

```protobuf
service QueueService {
  // Unary RPCs
  rpc Enqueue(EnqueueRequest) returns (EnqueueResponse);
  rpc Dequeue(DequeueRequest) returns (DequeueResponse);
  rpc Complete(CompleteRequest) returns (CompleteResponse);
  rpc Fail(FailRequest) returns (FailResponse);
  rpc RenewLease(RenewLeaseRequest) returns (RenewLeaseResponse);
  rpc Release(ReleaseRequest) returns (ReleaseResponse);
  rpc GetJob(GetJobRequest) returns (GetJobResponse);
  rpc GetQueueStats(GetQueueStatsRequest) returns (GetQueueStatsResponse);
  
  // Server-side streaming - continuous job delivery
  rpc StreamJobs(StreamJobsRequest) returns (stream Job);
  
  // Bidirectional streaming - real-time job processing
  rpc ProcessJobs(stream ProcessRequest) returns (stream ProcessResponse);
}

service WorkerService {
  rpc Register(RegisterWorkerRequest) returns (RegisterWorkerResponse);
  rpc Heartbeat(HeartbeatRequest) returns (HeartbeatResponse);
  rpc Deregister(DeregisterRequest) returns (DeregisterResponse);
}
```

**gRPC Features:**
- **Port**: `:50051` (HTTP/2)
- **Health Service**: `grpc.health.v1.Health` for load balancer probes
- **Reflection**: Enabled for debugging with grpcurl/Postman
- **Auth**: Same API key validation as REST (bcrypt, org context)
- **Streaming**: `StreamJobs` for push-based job delivery, `ProcessJobs` for bidirectional workflows

---

## Data Flow

### Job Lifecycle

```
┌─────────┐    ┌───────────┐    ┌────────────┐    ┌───────────┐
│ Created │───▶│  Pending  │───▶│ Processing │───▶│ Completed │
└─────────┘    └─────┬─────┘    └─────┬──────┘    └─────┬─────┘
                     │                │                  │
                     │                │ (failure)        │ (unblock children)
                     │                ▼                  ▼
                     │          ┌──────────┐      ┌─────────────┐
                     │          │  Failed  │      │ Child Jobs  │
                     │          └────┬─────┘      │dependencies │
                     │               │            │    met      │
                     │    (retry)    │ (max retry)└─────────────┘
                     ◀───────────────┤
                                     ▼
                              ┌────────────┐
                              │ Deadletter │───▶ Child jobs cancelled
                              └────────────┘
```

### Job Dependencies (DAG Workflows)

Jobs can have parent-child dependencies. Child jobs are blocked until their parent completes:

1. When a parent job **completes**: Child jobs have `dependencies_met` set to `TRUE`
2. When a parent job **fails/deadletters/cancels**: Child jobs are automatically cancelled
3. The scheduler periodically checks for orphaned dependencies (safety net)

### Webhook Flow

```
┌──────────┐     ┌───────────────┐     ┌─────────┐     ┌──────────┐
│ External │────▶│ /webhooks/xxx │────▶│ Verify  │────▶│ Enqueue  │
│  Source  │     │    Endpoint   │     │Signature│     │   Job    │
└──────────┘     └───────────────┘     └─────────┘     └──────────┘
```

### Real-time Updates

```
┌────────────┐           ┌─────────────┐           ┌────────────┐
│   Client   │◀─────────▶│  WebSocket  │◀──────────│   Redis    │
│  (Browser) │   JSON    │   Handler   │   Pub/Sub │   Cache    │
└────────────┘           └─────────────┘           └────────────┘
                                                         ▲
                                                         │
┌────────────┐                                    ┌──────┴─────┐
│ Job Status │────────────────────────────────────▶│  Publish   │
│   Change   │                                    │   Event    │
└────────────┘                                    └────────────┘
```

Every change of a job or a worker goes through one place (`src/announce.rs`), whether REST, gRPC, the
scheduler or a workflow made it. It hands the realtime event to Redis, on the channel
`org:{organization}:events`, and the matching event to the outgoing webhooks. Realtime events are not
stored: a client that is not connected misses them.

---

## Database Design

### Entity Relationship

```
┌─────────────────┐     ┌─────────────────┐
│  organizations  │────▶│      jobs       │
└─────────────────┘     └────────┬────────┘
        │                        │
        │                        ▼
        │               ┌─────────────────┐
        │               │   job_history   │
        │               └─────────────────┘
        │
        ▼               ┌─────────────────┐
┌─────────────────┐     │job_dependencies │
│    api_keys     │     └─────────────────┘
└─────────────────┘              ▲
        │                        │
        ▼               ┌────────┴────────┐
┌─────────────────┐     │    workflows    │
│    workers      │     └─────────────────┘
└─────────────────┘
        │               ┌─────────────────┐
        ▼               │    schedules    │
┌─────────────────┐     └─────────────────┘
│  queue_config   │              │
└─────────────────┘              ▼
                        ┌─────────────────┐
                        │  schedule_runs  │
                        └─────────────────┘
```

### Key Tables

| Table | Purpose | Key Indexes |
|-------|---------|-------------|
| `jobs` | Main job storage | status, queue_name, scheduled_at, priority |
| `workers` | Worker registry | status, last_heartbeat |
| `organizations` | Multi-tenancy | slug (unique) |
| `api_keys` | Authentication | key_hash |
| `workflows` | DAG orchestration | status |
| `schedules` | Cron definitions | next_run_at, is_active |

### Tenant Isolation

Tenant isolation is enforced at the application layer: every query explicitly
filters by the authenticated `organization_id`. RLS policies exist in the
migrations, but they are **not active as a runtime backstop** today — the
application connects as the table owner without `FORCE ROW LEVEL SECURITY`,
and the `app.current_org_id` setting is never bound per request. Do not rely
on them; keep the explicit `WHERE organization_id` predicate on every query.

```sql
-- Declared in migrations, currently inert at runtime (see above):
ALTER TABLE jobs ENABLE ROW LEVEL SECURITY;

CREATE POLICY jobs_org_isolation ON jobs
    FOR ALL
    USING (organization_id = current_setting('app.current_org_id', true));
```

Making RLS a real backstop requires a non-owner application role,
`FORCE ROW LEVEL SECURITY` on every tenant table, and a transaction-local
`set_config('app.current_org_id', $org, true)` at the start of each request.

---

## API Design

### REST Conventions

| Method | Path Pattern | Purpose |
|--------|--------------|---------|
| GET | /resources | List resources |
| POST | /resources | Create resource |
| GET | /resources/{id} | Get single resource |
| PUT | /resources/{id} | Update resource |
| DELETE | /resources/{id} | Delete resource |
| POST | /resources/{id}/action | Custom action |

### Authentication

```
Authorization: Bearer <api_key>
   or
Authorization: Bearer <jwt_token>
```

### Response Format

**Success:**
```json
{
  "id": "job-123",
  "status": "pending",
  "created_at": "2024-01-01T00:00:00Z"
}
```

**Error:**
```json
{
  "code": "validation_error",
  "message": "Invalid request",
  "details": {
    "queue_name": "required"
  }
}
```

### Pagination

Job lists page with `limit` (default 50, at most 100) and `offset`; there is no cursor. Rows that tie
on the sort column are ordered by job id, so pages do not repeat or skip rows:

```
GET /api/v1/jobs?status=failed,deadletter&limit=50&offset=50
```

The body is a plain array. The `X-Has-More: true|false` response header says whether another page
follows (the server fetches one row past the page to know), so a client pages until it reads `false`.
Job lists also run under a statement timeout (`400 QUERY_TIMEOUT` when a list is too broad to answer
in time).

---

## Security Model

### Defense in Depth

```
┌─────────────────────────────────────────┐
│        1. Network Security              │
│   (TLS, Firewall, Network Policies)     │
├─────────────────────────────────────────┤
│        2. Rate Limiting                 │
│   (Per-IP, Per-Org, Per-API-Key)       │
├─────────────────────────────────────────┤
│        3. Authentication                │
│   (API Keys, JWT, bcrypt hashing)      │
├─────────────────────────────────────────┤
│        4. Authorization                 │
│   (organization_id filter, Queue ACLs) │
├─────────────────────────────────────────┤
│        5. Input Validation              │
│   (Schema validation, Sanitization)    │
├─────────────────────────────────────────┤
│        6. Security Headers              │
│   (CSP, HSTS, X-Frame-Options, etc)    │
└─────────────────────────────────────────┘
```

### API Key Security

- Keys are hashed with bcrypt (cost=12)
- Prefix-based lookup for efficient validation
- Keys can have expiration dates, queue restrictions, and a per-key rate limit (requests per minute) that can only lower the organization limit
- Key cache invalidated immediately on revoke

### JWT Tokens

- Access tokens: 24 hour expiry
- Refresh tokens: 30 day expiry
- Blacklist stored in Redis
- Claims include org_id, queues, permissions

### Multi-Tenant Isolation

All operations are scoped to the authenticated organization by explicit
`WHERE organization_id` predicates in every query. (RLS policies are declared
in migrations but are not an active runtime control — see Tenant Isolation
above.)

**Isolation enforced at:**
- Query level (explicit organization_id filter in every statement)
- API handlers (org context required)
- Cache keys (org-prefixed namespaces)
- Redis pub/sub (org-scoped channels)
- gRPC operations (uses auth context, ignores client-provided org_id)

### Request Limits

| Resource | Limit |
|----------|-------|
| Request body | 2 MiB (bulk enqueue: up to 32 MiB) |
| Job payload | by plan: 64 KB Free, 256 KB Starter, 1 MB Pro and Enterprise |
| gRPC payload | 1MB |
| Webhook payload | 5MB limit in code, but the 2 MiB request body limit applies first |
| List page size | 100 |
| Bulk enqueue | 100 jobs |

### Webhook Security

- GitHub: HMAC-SHA256 signature verification
- Stripe: Signature + timestamp validation (5 min max age)
- Custom: Required X-Webhook-Token header
- Outbound: HTTPS required in production (SSRF protection)

---

## Scalability Patterns

### Horizontal Scaling

```
                    ┌─────────────────┐
                    │  Load Balancer  │
                    └────────┬────────┘
           ┌─────────────────┼─────────────────┐
           ▼                 ▼                 ▼
    ┌─────────────┐   ┌─────────────┐   ┌─────────────┐
    │  Backend 1  │   │  Backend 2  │   │  Backend N  │
    └──────┬──────┘   └──────┬──────┘   └──────┬──────┘
           │                 │                 │
           └─────────────────┴─────────────────┘
                             │
              ┌──────────────┼──────────────┐
              ▼              ▼              ▼
       ┌──────────┐   ┌──────────┐   ┌──────────┐
       │PostgreSQL│   │PgBouncer │   │  Redis   │
       │ Primary  │   │ (Pool)   │   │ Cluster  │
       └──────────┘   └──────────┘   └──────────┘
```

### Connection Pooling

- PgBouncer in transaction mode
- Each backend: 25 connections to bouncer
- Bouncer: 100 connections to PostgreSQL
- Result: 10 backends × 25 = 250 virtual connections

### Caching Strategy

| Data | Cache Location | TTL |
|------|----------------|-----|
| API Keys | Redis | 1 hour |
| Queue Config | Redis | 5 minutes |
| Job Status (hot) | Redis | 30 seconds |
| Rate Limit Counters | Redis | Per window |

### Queue Partitioning

For high-volume queues, consider partitioning by:
- Time (daily/weekly partitions)
- Organization (separate tables)
- Queue name (sharding)

None of this is in place: the live `jobs` table is a single table. The empty `jobs_partitioned`
table that migration `20241209000009` creates is not a ready-made path to it, and swapping it in
for `jobs` would break idempotency (see the warning under "Queue Partitioning" in
[operations.md](operations.md)).

---

## Performance Characteristics

There are no published benchmark figures. Throughput and latency depend on your database, its disk and the
network between them: measure with your own workload (`loadtest/` holds scripts for it).

### Capacity Planning

| Component | 1K req/s | 10K req/s | 100K req/s |
|-----------|----------|-----------|------------|
| Backend Pods | 2 | 10 | 50 |
| PostgreSQL | 1 primary | 1 primary + 2 read | Cluster |
| Redis | 1 node | Sentinel | Cluster |
| PgBouncer | 1 | 2 | 4 |

---

## Request Limits

| Resource | Limit |
|----------|-------|
| Request body | 2 MiB (bulk enqueue: up to 32 MiB) |
| Job payload | by plan: 64 KB Free, 256 KB Starter, 1 MB Pro and Enterprise |
| gRPC payload | 1MB |
| Webhook payload | 5MB limit in code, but the 2 MiB request body limit applies first |
| List page size | 100 |
| Bulk enqueue | 100 jobs |

---

## Deployment Options

| Option | Best For | Maintenance |
|--------|----------|-------------|
| Managed Cloud | Most teams | Zero maintenance |
| Docker Compose | Development, small deployments | Basic ops required |
| Kubernetes/Helm | Large scale, air-gapped | Full ops team |

---

## Further Reading

- [Deployment Guide](./deployment.md)
- [API Usage Guide](./api-usage.md)
- [gRPC Server Guide](./grpc-server.md)
- [Operations Guide](./operations.md)
- [API Reference](../openapi.yaml)
- [Load Testing](../../loadtest/README.md)
