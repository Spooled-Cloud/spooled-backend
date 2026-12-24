# gRPC Server Guide

This guide covers the gRPC server implementation in Spooled Backend, including configuration, available services, testing, and troubleshooting.

## Overview

Spooled Backend provides a high-performance gRPC API alongside the REST API for job queue operations. The gRPC server uses [tonic](https://github.com/hyperium/tonic) (Rust's async gRPC implementation) with Protocol Buffers.

### Features

- **QueueService**: Job queue operations (enqueue, dequeue, complete, fail, etc.)
- **WorkerService**: Worker lifecycle management (register, heartbeat, deregister)
- **Health Service**: Standard gRPC health checks (`grpc.health.v1.Health`)
- **Reflection Service**: Service discovery for debugging tools like `grpcurl`
- **Optional TLS**: For secure connections (required for Cloudflare Tunnel)
- **Server-side streaming**: `StreamJobs` for continuous job delivery
- **Bidirectional streaming**: `ProcessJobs` for real-time job processing

## Configuration

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `GRPC_PORT` | `50051` | Port for the gRPC server |
| `HOST` | `0.0.0.0` | Host address to bind to |
| `GRPC_TLS_ENABLED` | `false` | Enable TLS for gRPC connections |
| `GRPC_TLS_CERT_PATH` | - | Path to TLS certificate (PEM format) |
| `GRPC_TLS_KEY_PATH` | - | Path to TLS private key (PEM format) |
| `GRPC_DEFAULT_LEASE_DURATION_SECS` | `300` | Lease for `Dequeue` / `StreamJobs` / `ProcessJobs` claims that send none (`0` = 300, at most 3600 s; at or below `WORKER_HEARTBEAT_INTERVAL_SECS` the server does not start); reported by `Register` |

### Example Startup

```bash
# Development (no TLS)
DATABASE_URL="postgres://spooled:spooled_password@localhost:5432/spooled" \
REDIS_URL="redis://localhost:6379" \
JWT_SECRET="local-dev-secret" \
REGISTRATION_MODE="open" \
RUST_ENV="development" \
cargo run --bin spooled-backend

# Production (with TLS)
DATABASE_URL="$DATABASE_URL" \
REDIS_URL="$REDIS_URL" \
JWT_SECRET="$JWT_SECRET" \
GRPC_PORT=50051 \
GRPC_TLS_ENABLED=true \
GRPC_TLS_CERT_PATH=/etc/ssl/certs/grpc.crt \
GRPC_TLS_KEY_PATH=/etc/ssl/private/grpc.key \
cargo run --release --bin spooled-backend
```

### TLS Configuration

gRPC TLS is required when an HTTPS ingress connects to the gRPC origin. The production Cloudflare Tunnel route uses `https://backend:50051` with HTTP/2 origin enabled and TLS verification disabled for the private self-signed origin certificate. Direct and public Health, reflection, and an authenticated application unary RPC were verified after deployment on 2026-07-13.

#### Automatic Self-Signed Certificate (Production Compose)

The production Compose stack generates a private self-signed origin certificate on first deployment. The certificate and key persist in the `grpc_tls` Docker volume, and the init service renews them during a deployment when less than 30 days remain. The backend mounts the volume read-only. No PEM files, host paths, or Docker Swarm secrets are required.

**Default setup (docker-compose.prod.yml):**
- TLS is enabled by default
- Certificate generation and renewal are automatic (`grpc-tls-init` stays Up/healthy after ensure; CI uses `GRPC_TLS_INIT_ONCE=1`)
- The private key is stored outside Git and container images (volume `grpc_tls`)
- Follow `BACKEND_IMAGE=ghcr.io/spooled-cloud/spooled-backend:latest` on production Portainer hosts (intentional; Pull and redeploy re-pulls). Override with a tag/digest only for temporary rollback.

#### Supplying Your Own Certificate

Deployments that require a CA-issued certificate can replace the `grpc_tls` volume through a platform-specific Compose override or orchestrator manifest. Mount the certificate and key read-only, keep them outside Git and container images, and set `GRPC_TLS_CERT_PATH` and `GRPC_TLS_KEY_PATH` to their in-container paths.

#### Disabling TLS

For local development or when TLS is terminated at a load balancer:

```bash
# Via environment variable
GRPC_TLS_ENABLED=false cargo run

# In docker-compose, override the environment:
services:
  backend:
    environment:
      GRPC_TLS_ENABLED: "false"
```

**Warning:** Without origin TLS, use an ingress that explicitly supports cleartext HTTP/2 (`h2c`) to the backend. Do not assume an HTTP/1 reverse proxy can carry gRPC.

## Available Services

### 1. QueueService (`spooled.v1.QueueService`)

Job queue operations for enqueueing, processing, and managing jobs.

| Method | Request | Response | Description |
|--------|---------|----------|-------------|
| `Enqueue` | `EnqueueRequest` | `EnqueueResponse` | Add a new job to the queue |
| `Dequeue` | `DequeueRequest` | `DequeueResponse` | Fetch jobs for processing (batch supported) |
| `Complete` | `CompleteRequest` | `CompleteResponse` | Mark a job as completed |
| `Fail` | `FailRequest` | `FailResponse` | Mark a job as failed (with retry option) |
| `RenewLease` | `RenewLeaseRequest` | `RenewLeaseResponse` | Extend job lease duration |
| `Release` | `ReleaseRequest` | `ReleaseResponse` | Give a claimed job back, for a worker that stops: it is `pending` again and no retry is counted |
| `GetJob` | `GetJobRequest` | `GetJobResponse` | Get job details by ID |
| `GetQueueStats` | `GetQueueStatsRequest` | `GetQueueStatsResponse` | Get queue statistics |
| `StreamJobs` | `StreamJobsRequest` | `stream Job` | Server-side streaming of jobs |
| `ProcessJobs` | `stream ProcessRequest` | `stream ProcessResponse` | Bidirectional streaming |

> **`Enqueue` timeouts**: if `timeout_seconds` is omitted (or `0`), the job
> timeout defaults to `300` seconds (matching the REST API).

> **Leases**: if `lease_duration_secs` (`Dequeue`, `StreamJobs`, `ProcessJobs`) is omitted or
> `0`, the lease is the server's
> `GRPC_DEFAULT_LEASE_DURATION_SECS`: 300 s unless the operator changes it (at most
> 3600 s, always longer than the heartbeat interval). This is separate from the REST default (`WORKER_LEASE_DURATION_SECS`, 30 s on
> Spooled Cloud) because some SDK calls, such as the Go SDK's `StreamJobs`, cannot send a
> lease. An explicit lease (5-3600 s) is honoured. For jobs that can run longer than the
> lease, send a longer one or call `RenewLease` before it expires. A `RenewLease` whose
> `extension_secs` is omitted or `0` keeps the length the lease was granted with.

**`Enqueue` limits** (same as REST, `INVALID_ARGUMENT` otherwise): queue name up to 100
characters, `max_retries` 0..100 (a negative value is rejected since 0.1.126; `0` means the queue
default, as proto3 cannot tell it from an omitted field), `priority` -100..100, `idempotency_key` up to 255 characters, `tags` up to 64 KB
as JSON, `scheduled_at` between years 1 and 9999 (an all-zero Timestamp means unset), no NUL
character in the payload, the tags or the key. `Complete` and `Fail` accept one and store the text
without it.
An empty or whitespace-only `idempotency_key` is no key, as on REST. A replay whose job is
outside the key's queue scope is `FAILED_PRECONDITION` `Idempotency key is already in use`
and does not return that job id.
A whole number below 2^53 in a Struct that a client sends (an `Enqueue` payload, a `Complete`
result) is stored as a JSON integer, so REST reads `42`, not `42.0`. The way back to a worker
is different, see "Numbers are doubles" below.

**Payloads and results are `google.protobuf.Struct`.** `Job.payload`, `Job.result`,
`EnqueueRequest.payload` and `CompleteRequest.result` are Struct fields, and the proto has no
JSON string or bytes field for them. REST accepts any JSON value; over gRPC two things differ:

- **Only a JSON object arrives.** A job whose payload (or result) is an array, a string, a
  number, a boolean or `null` reaches a gRPC worker (`Dequeue`, `StreamJobs`, `ProcessJobs`,
  `GetJob`) with the `payload` (or `result`) field **absent**, and no error. A job enqueued
  over gRPC without a payload is stored as `{}` and arrives as an empty Struct, so an absent
  field means the value was not an object; `GET /api/v1/jobs/{id}` over REST returns it. An
  object is delivered whole, with anything nested inside it (arrays, strings, nulls).
- **Numbers are doubles.** A Struct number is a double on the wire, and the server sends every
  JSON number to a worker that way: `{"n": 42}` arrives as `42.0` (a float) in Python, Go and
  PHP, and as `42` in JavaScript, which has one number type. Do not test a received number
  with an integer type check. A whole value below 2^53 (2^53 = 9007199254740992) is exact in a
  double, so converting it back to an integer in the worker is safe. At 2^53 or more a double
  cannot hold every integer and the value can be rounded: `9007199254740993` arrives as
  `9007199254740992.0`. A client cannot send such an integer exactly either, because its own
  Struct holds a double. In the other direction a whole number below 2^53 that a client sends
  in a Struct is stored as a JSON integer (`42`, see the `Enqueue` limits above).
  REST keeps every integer exactly, in both directions.

Jobs that carry non-object payloads or integers of 2^53 or more (snowflake ids, 64-bit
counters) belong on REST, or the value has to be wrapped: put the array in an object
(`{"items": [1, 2]}`) and send a large integer as a string. Lifting the limit needs new proto
fields (for example `bytes payload_json`) and matching changes in every SDK, so it is
documented here rather than changed (tracked as BEGRPC-05).

**Responses and messages**: a `Dequeue` batch stops at about 3 MiB so it fits the 4 MiB
message limit (it always returns at least one job; the rest stay pending). A job too large for
one message is dead-lettered with the reason `Job too large for a gRPC message`.

**A lost lease** (`Complete`, `Fail`, `RenewLease`, `Release`) is `FAILED_PRECONDITION` with "Lease expired" or,
while another claim holds the job, "lease_id does not match the job's current lease; this worker no
longer holds it" (inside `ProcessJobs`: error code `LEASE_EXPIRED`), like REST's `409 LEASE_EXPIRED`.
That is the answer whatever became of the job since: requeued, claimed again, finished or
dead-lettered. Stop working on it. Repeating a `Complete` or `Fail` that was applied, with the same
`lease_id`, succeeds and changes nothing; another call for a job this lease has settled is
`FAILED_PRECONDITION` `Job is already <status>` (`CONFLICT`). `NOT_FOUND` means there is no such job
in the organization and the key's queues.

**`ProcessJobs` queue names**: a `dequeue` message validates its queue name like unary `Dequeue`
(1-100 characters of letters, digits, `-`, `_` and `.`, not starting with `.` or `-`). A bad name is
an `error` response with code `INVALID_ARGUMENT` and the validator's message, not `NO_JOBS`, which a
worker takes for an empty queue and polls again.

**`StreamJobs`**: a stream hands the worker one job at a time. The next job is sent once the
previous one is completed or failed, released, or its lease has run out, so settle each job with
`Complete` or `Fail`; to run several jobs at once, open one stream per job slot. A job claimed
but not yet handed over when the client disconnects goes back to pending without using a
retry. At most 100 open streams per organization per server (`RESOURCE_EXHAUSTED` beyond
that). The rate limit is charged when the stream opens and per delivered job, not per idle
poll; a stream over its limit waits instead of ending.

**When the server stops**, `StreamJobs` and `ProcessJobs` end with `UNAVAILABLE` and claim nothing more. Open a
new stream; a job you hold stays yours until its lease ends, and is completed on any connection.

**Errors from authentication**: `UNAUTHENTICATED` for a bad key, `UNAVAILABLE` (retry) when
the key could not be checked: the database cannot be reached, or a key created before
0.1.90 (no `lookup_hash` yet) waited for the bcrypt scan of such keys longer than about one
scan (at most 10 s) while other unknown keys held it. It authenticates on a retry.

### 2. WorkerService (`spooled.v1.WorkerService`)

Worker lifecycle management for registering and monitoring workers.

| Method | Request | Response | Description |
|--------|---------|----------|-------------|
| `Register` | `RegisterWorkerRequest` | `RegisterWorkerResponse` | Register a worker (optional stable `worker_id`) |
| `Heartbeat` | `HeartbeatRequest` | `HeartbeatResponse` | Send worker heartbeat |
| `Deregister` | `DeregisterRequest` | `DeregisterResponse` | Deregister a worker |

`Register` returns `lease_duration_secs` = the lease a gRPC claim without one gets
(`GRPC_DEFAULT_LEASE_DURATION_SECS`, 300 by default) and `heartbeat_interval_secs` =
`WORKER_HEARTBEAT_INTERVAL_SECS`.
Send `worker_id` (1-128 characters: letters, digits, `-`, `_`, `.`) to make registration an upsert:
a worker that restarts with the same id updates its row and is not counted twice against the
plan's `max_workers`. An id belongs to your organization: others may use the same one. For a
queue-scoped key, the id of a worker of your organization that serves a queue outside the key's
queues is `ALREADY_EXISTS` ("This worker_id cannot be used: register with a different worker_id, or
omit it to get a generated one"). Registration is
checked under the same lock as REST, so concurrent registrations cannot exceed the limit.
Healthy, degraded and draining workers (draining only while they keep heartbeating, 2 minutes)
count toward the limit. Limits: metadata 64 KB, `worker_type` and `version` 50 characters,
`max_concurrency` 1-100 (larger values are lowered, 0 means 5). `Heartbeat` without metadata
keeps the stored metadata, and without a status keeps the stored status. A `Register` queue name is
1-100 characters (counted as characters, not bytes) of letters, digits, `-`, `_` and `.` that does
not start with `.` or `-` (`INVALID_ARGUMENT`; the names a job can be claimed from), as on REST and
in `Enqueue`; a `Heartbeat`
status must be `healthy`, `degraded`, `draining` or `offline` (`INVALID_ARGUMENT` otherwise; it used
to be rewritten to `healthy`). `Deregister` releases only the worker's jobs whose lease has
expired; a live lease stays with the worker.

**Settlement details (same as REST).** `Complete` without a `result` stores NULL (an explicit empty
Struct stores `{}`). `Fail` with retries left sets the job `scheduled` until
its backoff elapses. `RenewLease` stamps the new expiry with the database clock and counts as a
sign of life of the worker.

### 3. Health Service (`grpc.health.v1.Health`)

Standard gRPC health checking protocol.

| Method | Request | Response | Description |
|--------|---------|----------|-------------|
| `Check` | `HealthCheckRequest` | `HealthCheckResponse` | Check service health |
| `Watch` | `HealthCheckRequest` | `stream HealthCheckResponse` | Watch health status |

## Authentication

All `QueueService` and `WorkerService` methods require authentication via one of:

- **API key credential**: send the API key value in the `x-api-key` gRPC metadata field, for example `x-api-key: sp_live_...`. The metadata field name is not the credential.
- **Bearer API key credential**: send the API key value in the `authorization` gRPC metadata field as `authorization: Bearer <api-key>`.

Although tools often call metadata entries “headers,” these names are HTTP/2/gRPC metadata. The health service does NOT require authentication.

### Example with API Key

```bash
grpcurl -plaintext \
  -H "x-api-key: sp_live_abc123..." \
  -d '{"queue_name":"my-queue"}' \
  localhost:50051 spooled.v1.QueueService/GetQueueStats
```

### Spooled Cloud Endpoint

For Spooled Cloud, gRPC is exposed as **TLS on 443**:

- `grpc.spooled.cloud:443` (TLS)

Example:

```bash
grpcurl \
  -H "x-api-key: sp_live_xxxx" \
  -d '{"queue_name":"my-queue"}' \
  grpc.spooled.cloud:443 spooled.v1.QueueService/GetQueueStats
```

## Testing with grpcurl

[grpcurl](https://github.com/fullstorydev/grpcurl) is a command-line tool for interacting with gRPC servers.

### Installation

```bash
# macOS
brew install grpcurl

# Linux
go install github.com/fullstorydev/grpcurl/cmd/grpcurl@latest
```

### List Available Services

```bash
grpcurl -plaintext localhost:50051 list
```

Output:
```
grpc.health.v1.Health
grpc.reflection.v1.ServerReflection
spooled.v1.QueueService
spooled.v1.WorkerService
```

### Describe a Service

```bash
grpcurl -plaintext localhost:50051 describe spooled.v1.QueueService
```

### Health Check

```bash
grpcurl -plaintext -d '{}' localhost:50051 grpc.health.v1.Health/Check
```

Output:
```json
{
  "status": "SERVING"
}
```

The status follows database reachability (checked every 10 s) and turns `NOT_SERVING` for the
whole server and for each service when the shutdown starts, before in-flight calls are drained
for up to 10 s. If the gRPC port is busy or the TLS certificate or key cannot be loaded, the
backend exits instead of running without gRPC.

### Check Specific Service Health

```bash
grpcurl -plaintext \
  -d '{"service": "spooled.v1.QueueService"}' \
  localhost:50051 grpc.health.v1.Health/Check
```

## Proto File Location

The Protocol Buffer definitions are located at:

```
spooled-backend/proto/spooled.proto
```

The proto file is compiled during the build process via `build.rs` using `tonic-prost-build`.

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                    Spooled Backend                          │
├─────────────────────────────────────────────────────────────┤
│  HTTP API (axum)          │  gRPC API (tonic)               │
│  Port: 8080               │  Port: GRPC_PORT (default 50051)│
├───────────────────────────┼─────────────────────────────────┤
│  REST endpoints           │  QueueService                   │
│  WebSocket                │  WorkerService                  │
│  SSE streaming            │  HealthService                  │
│                           │  ReflectionService              │
├───────────────────────────┴─────────────────────────────────┤
│                    Shared Services                          │
│  - Database (PostgreSQL)                                    │
│  - Cache (Redis)                                            │
│  - Metrics (Prometheus)                                     │
│  - Authentication                                           │
└─────────────────────────────────────────────────────────────┘
```

## Troubleshooting

### Port Already in Use

**Symptom**: Server logs show `Address already in use` error for gRPC port.

**Common Causes**:
1. Another instance of spooled-backend is running
2. Another service is using the port (e.g., Multipass uses 50051)
3. Previous process didn't shut down cleanly

**Solutions**:

```bash
# Check what's using the port
lsof -i :50051

# Or with netstat
netstat -vanp tcp | grep 50051

# Use a different port
GRPC_PORT=50052 cargo run --bin spooled-backend

# Kill conflicting process (if safe)
pkill -f spooled-backend
```

**Note**: On macOS, port 50051 is commonly used by:
- **Multipass** (Ubuntu VM manager) - uses `launchd` to reserve the port
- **Docker Desktop** - some configurations use this port

If you see `launchd` using the port, use `GRPC_PORT=50052` instead.

### Connection Refused

**Symptom**: Client gets "connection refused" when connecting.

**Checklist**:
1. Verify the server is running: `lsof -i :50051`
2. Check server logs for startup errors
3. Verify the correct port is being used
4. Check firewall rules

### TLS Certificate Issues

**Symptom**: TLS handshake failures or certificate errors.

**Solutions**:
1. Verify certificate paths are correct
2. Ensure certificate is in PEM format
3. Check certificate validity: `openssl x509 -in cert.pem -text -noout`
4. Verify certificate matches the hostname being used

### Authentication Errors

**Symptom**: `Unauthenticated: Missing x-api-key or authorization header`

Here `x-api-key` and `authorization` are metadata field names. The credential is the API key value placed in `x-api-key`, or the API key placed after `Bearer` in `authorization`. REST dashboard JWTs are not accepted by the gRPC services.

**Solutions**:
1. Include the API key header: `-H "x-api-key: sp_live_..."` (or legacy `sk_live_...`)
2. Or use bearer API key metadata: `-H "Authorization: Bearer sp_live_..."`
3. Verify the API key is valid and not expired
4. Check the organization has the correct permissions

### Reflection Not Working

**Symptom**: `grpcurl list` shows empty or incomplete results.

**Solutions**:
1. Ensure reflection service is enabled (it is by default)
2. Try with `-plaintext` flag for non-TLS connections
3. For TLS, use appropriate flags: `-insecure` or `-cacert`

## Performance Tuning

The gRPC server is tuned for high concurrency and low latency.

### Default Optimizations

The server automatically applies:
- **HTTP/2 Keepalive**: Pings every 10s to keep connections alive through load balancers
- **TCP Keepalive**: Prevents silent connection drops
- **TCP_NODELAY**: Disables Nagle's algorithm for lower latency
- **Concurrency**: Supports up to 200 concurrent streams per connection
- **Window Sizes**: 1MB connection window, 512KB stream window

### Throughput vs Latency

Performance depends on payload size, database capacity, TLS termination, and network
path. Benchmark the target deployment with the checked-in `loadtest/` tools rather
than relying on environment-independent throughput or latency figures.

### Cloudflare Tunnel Configuration

Cloudflare Tunnel **requires HTTPS** for HTTP/2 (gRPC). You cannot use plaintext HTTP.

**Required settings:**
1. `GRPC_TLS_ENABLED=true` in docker-compose (default)
2. Service Type: `HTTPS`, URL: `backend:50051`
3. HTTP2 Connection: `ON`
4. No TLS Verify: `ON` (for self-signed certificates)

### Connection Pooling

gRPC uses HTTP/2 which supports multiplexing multiple requests over a single connection. This is more efficient than REST for high-throughput scenarios. Clients should reuse the `SpooledGrpcClient` instance to benefit from connection pooling.

For continuous job processing, prefer:
- `StreamJobs` (server-side streaming) for simple job delivery
- `ProcessJobs` (bidirectional streaming) for real-time processing with acknowledgments
- WebSocket endpoint (`/api/v1/ws`) for REST API clients

## SDK Support

The gRPC API is supported by the official SDKs:

- **Node.js SDK** (`@spooled/sdk`): Full gRPC support with `@grpc/grpc-js`
- **Python SDK** (`spooled`): Full gRPC support with `grpcio`
- **Go SDK** (`spooled-sdk-go`): Production ready - [Documentation](https://pkg.go.dev/github.com/spooled-cloud/spooled-sdk-go)
- **PHP SDK** (`spooled-cloud/spooled`): Full gRPC support with `ext-grpc`

### Node.js SDK Example

```typescript
import { SpooledClient } from '@spooled/sdk';

const client = new SpooledClient({
  apiKey: 'sp_live_...',
  grpc: {
    enabled: true,
    host: 'localhost',
    port: 50051,
  },
});

// Use gRPC for job operations
const { jobId } = await grpcClient.queue.enqueue({
  queueName: 'my-queue',
  payload: { key: 'value' },
});
```

## Related Documentation

- [API Usage Guide](./api-usage.md) - REST API documentation
- [Quickstart](./quickstart.md) - Cloud and self-hosted setup
- [Deployment Guide](./deployment.md) - Production deployment
- [Security Policy](../../SECURITY.md) - Reporting and deployment best practices
