# SDKs Guide

Official SDKs for integrating with Spooled Cloud.

## Table of Contents

1. [Overview](#overview)
2. [Node.js SDK](#nodejs-sdk)
3. [Python SDK](#python-sdk)
4. [Go SDK](#go-sdk)
5. [PHP SDK](#php-sdk)
6. [REST API](#rest-api)
7. [gRPC API](#grpc-api)

---

## Overview

Spooled provides official SDKs for popular languages, plus REST and gRPC APIs for any platform.

| SDK | Status | Package |
|-----|--------|---------|
| **Node.js** | ✅ Production Ready | `@spooled/sdk` |
| **Python** | ✅ Production Ready | `spooled` |
| **Go** | ✅ Production Ready | `github.com/spooled-cloud/spooled-sdk-go` |
| **PHP** | ✅ Production Ready | `spooled-cloud/spooled` |
| **REST API** | ✅ Stable | Any HTTP client |
| **gRPC API** | ✅ Stable | Any gRPC client |

---

## Node.js SDK

### Installation

```bash
npm install @spooled/sdk
```

### Quick Start

```typescript
import { SpooledClient, SpooledWorker } from '@spooled/sdk';

// Initialize client
const client = new SpooledClient({
  apiKey: process.env.SPOOLED_API_KEY!,
  // baseUrl: 'http://localhost:8080'  // For self-hosted
});

// Create a job
const job = await client.jobs.create({
  queueName: 'emails',
  payload: {
    to: 'user@example.com',
    subject: 'Welcome!',
    template: 'welcome'
  },
  idempotencyKey: `welcome-${userId}`,
  maxRetries: 5
});

console.log(`Queued job: ${job.id}`);
```

### Client API

```typescript
// Jobs
const { id } = await client.jobs.create({ queueName: 'emails', payload: { to: 'user@example.com' } });
const job = await client.jobs.get(id);
const page = await client.jobs.list({ queueName: 'emails', status: 'pending', limit: 50 });
await client.jobs.cancel(id);
// await client.jobs.retry(failedId); // only for a failed or dead-lettered job

// Bulk operations
const bulk = await client.jobs.bulkEnqueue({
  queueName: 'emails',
  jobs: [{ payload: { id: 1 } }, { payload: { id: 2 } }],
});

// Queues
const queues = await client.queues.list();
const stats = await client.queues.getStats('emails');
await client.queues.pause('emails');
await client.queues.resume('emails');

// Schedules
const schedule = await client.schedules.create({
  name: 'Daily Report',
  cronExpression: '0 9 * * *',
  timezone: 'America/New_York',
  queueName: 'reports',
  payloadTemplate: { type: 'daily' },
});
await client.schedules.trigger(schedule.id);
```

### Worker

```typescript
const worker = new SpooledWorker(client, {
  queueName: 'emails',
  concurrency: 10,
});

// Return to complete the job, throw to fail it (it is retried up to maxRetries).
worker.process(async (ctx) => {
  const { to, subject, template } = ctx.payload as { to: string; subject: string; template: string };
  await sendEmail({ to, subject, template });
  return { sent: true };
});

worker.on('job:failed', ({ jobId, error, willRetry }) => {
  console.error(`Job ${jobId} failed: ${error} (will retry: ${willRetry})`);
});

await worker.start();
```

### gRPC Client

The worker above uses REST. For gRPC, use `SpooledGrpcClient` (TLS is used except for `localhost`):

```typescript
import { SpooledGrpcClient } from '@spooled/sdk';

const grpc = new SpooledGrpcClient({
  address: 'grpc.spooled.cloud:443', // self-hosted local dev: 'localhost:50051'
  apiKey: process.env.SPOOLED_API_KEY!,
});

await grpc.queue.enqueue({ queueName: 'emails', payload: { to: 'user@example.com' } });

const { workerId } = await grpc.workers.register({ queueName: 'emails', hostname: 'my-host' });
const { jobs } = await grpc.queue.dequeue({ queueName: 'emails', workerId, batchSize: 10 });

for (const job of jobs) {
  // ... do the work, then complete with the lease the job came with
  await grpc.queue.complete({
    jobId: job.id,
    workerId,
    leaseId: job.leaseId!,
    result: { success: true },
  });
}

await grpc.workers.deregister(workerId);
grpc.close();
```

---

## Python SDK

### Installation

```bash
pip install spooled

# With all extras (gRPC, realtime)
pip install spooled[all]
```

### Quick Start

```python
from spooled import SpooledClient, SpooledWorker
import os

# Initialize client
client = SpooledClient(
    api_key=os.environ["SPOOLED_API_KEY"],
    # base_url="http://localhost:8080"  # For self-hosted
)

# Create a job
job = client.jobs.create({
    "queue_name": "image-processing",
    "payload": {
        "image_url": "https://example.com/image.jpg",
        "operations": ["resize", "compress"]
    },
    "idempotency_key": f"process-image-{image_id}",
    "max_retries": 3
})

print(f"Queued job: {job.id}")
```

### Client API

```python
# Jobs
created = client.jobs.create({"queue_name": "emails", "payload": {"to": "user@example.com"}})
job = client.jobs.get(created.id)
jobs = client.jobs.list({"queue_name": "emails", "status": "pending", "limit": 50})
client.jobs.cancel(created.id)
# client.jobs.retry(failed_id)  # only for a failed or dead-lettered job

# Bulk operations
result = client.jobs.bulk_enqueue({
    "queue_name": "emails",
    "jobs": [{"payload": {"id": 1}}, {"payload": {"id": 2}}],
})

# Queues
queues = client.queues.list()
stats = client.queues.get_stats("emails")
client.queues.pause("emails")
client.queues.resume("emails")

# Schedules
schedule = client.schedules.create({
    "name": "Daily Report",
    "cron_expression": "0 9 * * *",
    "timezone": "America/New_York",
    "queue_name": "reports",
    "payload_template": {"type": "daily"},
})
client.schedules.trigger(schedule.id)
```

### Worker

```python
from spooled.worker import SpooledWorker

worker = SpooledWorker(client, "image-processing", concurrency=10)

# Return to complete the job, raise to fail it (it is retried up to max_retries).
@worker.process
def process_image(ctx):
    result = run_image_pipeline(ctx.payload["image_url"], ctx.payload["operations"])
    return {"output_url": result}

worker.start()  # blocks until worker.stop() or a signal
```

---

## Go SDK

The Go SDK provides idiomatic Go with full type safety, gRPC support, worker runtime, and comprehensive test coverage (190+ tests).

### Installation

```bash
go get github.com/spooled-cloud/spooled-sdk-go
```

### Quick Start

```go
package main

import (
    "context"
    "fmt"
    "os"

    "github.com/spooled-cloud/spooled-sdk-go/spooled"
    "github.com/spooled-cloud/spooled-sdk-go/spooled/resources"
)

func main() {
    client, err := spooled.NewClient(
        spooled.WithAPIKey(os.Getenv("SPOOLED_API_KEY")),
        // spooled.WithBaseURL("http://localhost:8080"),  // For self-hosted
    )
    if err != nil {
        panic(err)
    }
    defer client.Close()

    resp, err := client.Jobs().Create(context.Background(), &resources.CreateJobRequest{
        QueueName: "webhook-delivery",
        Payload: map[string]interface{}{
            "url":   "https://customer.example.com/webhook",
            "event": "order.completed",
        },
        IdempotencyKey: stringPtr("order-webhook-123"),
        MaxRetries:     intPtr(5),
    })
    if err != nil {
        panic(err)
    }

    fmt.Printf("Queued job: %s\n", resp.ID)
}

func stringPtr(s string) *string { return &s }
func intPtr(i int) *int { return &i }
```

### Client API

```go
ctx := context.Background()

// Jobs
created, err := client.Jobs().Create(ctx, &resources.CreateJobRequest{
    QueueName: "emails",
    Payload:   map[string]any{"to": "user@example.com"},
})
check(err)
job, err := client.Jobs().Get(ctx, created.ID)
queueName, status := "emails", resources.JobStatus("pending")
jobs, err := client.Jobs().List(ctx, &resources.ListJobsParams{QueueName: &queueName, Status: &status})
err = client.Jobs().Cancel(ctx, created.ID)
// _, err = client.Jobs().Retry(ctx, failedID) // only for a failed or dead-lettered job

// Bulk operations
result, err := client.Jobs().BulkEnqueue(ctx, &resources.BulkEnqueueRequest{
    QueueName: "emails",
    Jobs:      []resources.BulkJobItem{{Payload: map[string]any{"id": 1}}},
})

// Queues
queues, err := client.Queues().List(ctx)
stats, err := client.Queues().GetStats(ctx, "emails")
_, err = client.Queues().Pause(ctx, "emails", nil)
_, err = client.Queues().Resume(ctx, "emails")

// Schedules
schedule, err := client.Schedules().Create(ctx, &resources.CreateScheduleRequest{
    Name:            "Daily Report",
    CronExpression:  "0 9 * * *",
    QueueName:       "reports",
    PayloadTemplate: map[string]any{"type": "daily"},
})
check(err)
_, err = client.Schedules().Trigger(ctx, schedule.ID)
```

### Worker

```go
package main

import (
    "context"
    "os"

    "github.com/spooled-cloud/spooled-sdk-go/spooled"
    "github.com/spooled-cloud/spooled-sdk-go/spooled/worker"
)

func main() {
    client, err := spooled.NewClient(spooled.WithAPIKey(os.Getenv("SPOOLED_API_KEY")))
    if err != nil {
        panic(err)
    }

    w := worker.NewWorker(client.Jobs(), client.Workers(), worker.Options{
        QueueName:   "emails",
        Concurrency: 10,
    })

    w.Process(func(job *worker.JobContext) (map[string]any, error) {
        to, _ := job.Payload["to"].(string)
        if err := sendEmail(to); err != nil {
            return nil, err // Will retry
        }
        return map[string]any{"sent": true}, nil
    })

    if err := w.Start(context.Background()); err != nil {
        panic(err)
    }
}
```

### gRPC Worker (High Throughput)

```go
package main

import (
    "context"
    "os"

    spooledgrpc "github.com/spooled-cloud/spooled-sdk-go/spooled/grpc"
)

func main() {
    ctx := context.Background()
    grpcClient, err := spooledgrpc.NewClient(spooledgrpc.ClientOptions{
        Address: "grpc.spooled.cloud:443", // or localhost:50051 for self-hosted
        APIKey:  os.Getenv("SPOOLED_API_KEY"),
    })
    if err != nil {
        panic(err)
    }
    defer grpcClient.Close()

    // Register worker
    resp, err := grpcClient.RegisterWorker(ctx, &spooledgrpc.RegisterWorkerRequest{
        QueueName:      "emails",
        Hostname:       "my-host",
        MaxConcurrency: 10,
    })
    if err != nil {
        panic(err)
    }

    // Dequeue and process jobs
    jobs, err := grpcClient.Dequeue(ctx, &spooledgrpc.DequeueRequest{
        QueueName: "emails",
        WorkerID:  resp.WorkerID,
        BatchSize: 10,
    })
    if err != nil {
        panic(err)
    }

    for _, job := range jobs.Jobs {
        // Process job...
        err := grpcClient.Complete(ctx, &spooledgrpc.CompleteRequest{
            JobID:    job.ID,
            WorkerID: resp.WorkerID,
            LeaseID:  job.LeaseID,
            Result:   map[string]any{"success": true},
        })
        if err != nil {
            panic(err)
        }
    }
}
```

### Documentation

- [GitHub Repository](https://github.com/spooled-cloud/spooled-sdk-go)
- [pkg.go.dev Documentation](https://pkg.go.dev/github.com/spooled-cloud/spooled-sdk-go)
- [Code Examples](https://github.com/spooled-cloud/spooled-sdk-go/tree/main/examples)

---

## PHP SDK

The PHP SDK provides a fully-featured client with PHP 8.2+ support, readonly DTOs, worker runtime, optional gRPC, and comprehensive error handling.

### Installation

```bash
composer require spooled-cloud/spooled

# With gRPC support (optional)
pecl install grpc protobuf
composer require grpc/grpc google/protobuf
```

### Quick Start

```php
<?php

use Spooled\SpooledClient;
use Spooled\Config\ClientOptions;

// Initialize client
$client = new SpooledClient(new ClientOptions(
    apiKey: getenv('SPOOLED_API_KEY'),
    // baseUrl: 'http://localhost:8080'  // For self-hosted
));

// Create a job
$job = $client->jobs->create([
    'queue' => 'emails',
    'payload' => [
        'to' => 'user@example.com',
        'subject' => 'Welcome!',
        'template' => 'welcome',
    ],
    'idempotencyKey' => "welcome-{$userId}",
    'maxRetries' => 5,
]);

echo "Queued job: {$job->id}\n";
```

### Client API

```php
<?php

// Jobs
$job = $client->jobs->create(['queue' => $queueName, 'payload' => $payload]);
$job = $client->jobs->get($jobId);
$jobs = $client->jobs->list(['queue' => $queueName, 'status' => 'pending', 'limit' => 50]);
$client->jobs->cancel($jobId);
// $client->jobs->retry($failedId); // only for a failed or dead-lettered job

// Bulk operations
$result = $client->jobs->bulkEnqueue([
    'queue' => 'emails',
    'jobs' => [
        ['payload' => ['id' => 1]],
        ['payload' => ['id' => 2]],
    ],
]);

// Queues
$queues = $client->queues->list();
$stats = $client->queues->getStats($queueName);
$client->queues->pause($queueName);
$client->queues->resume($queueName);

// Schedules
$schedule = $client->schedules->create([
    'name' => 'Daily Report',
    'cronExpression' => '0 9 * * *',
    'timezone' => 'America/New_York',
    'queue' => 'reports',
    'payloadTemplate' => ['type' => 'daily'],
]);
$client->schedules->trigger($scheduleId);

// Workflows
$workflow = $client->workflows->create([
    'name' => 'user-onboarding',
    'jobs' => [
        ['key' => 'create-account', 'queue' => 'users', 'payload' => ['email' => 'user@example.com']],
        ['key' => 'send-email', 'queue' => 'emails', 'dependsOn' => ['create-account'], 'payload' => ['template' => 'welcome']],
    ],
]);
```

### Worker

```php
<?php

use Spooled\SpooledClient;
use Spooled\Config\ClientOptions;
use Spooled\Worker\SpooledWorker;
use Spooled\Worker\WorkerConfig;
use Spooled\Worker\JobContext;

$client = new SpooledClient(new ClientOptions(
    apiKey: getenv('SPOOLED_API_KEY'),
));

$worker = new SpooledWorker($client, new WorkerConfig(
    queueName: 'emails',
    concurrency: 10,
));

$worker->process(function (JobContext $ctx): array {
    $to = $ctx->get('to');
    $subject = $ctx->get('subject');
    
    try {
        sendEmail($to, $subject);
        return ['sent' => true];
    } catch (\Exception $e) {
        throw $e; // Will retry
    }
});

// Handle graceful shutdown
pcntl_signal(SIGTERM, fn() => $worker->stop());
pcntl_signal(SIGINT, fn() => $worker->stop());

$worker->start();
```

### gRPC Client (High Throughput)

```php
<?php

use Spooled\SpooledClient;
use Spooled\Config\ClientOptions;

$client = new SpooledClient(new ClientOptions(
    apiKey: getenv('SPOOLED_API_KEY'),
    grpcAddress: 'grpc.spooled.cloud:443', // or 'localhost:50051' for self-hosted
));

// Get gRPC client
$grpc = $client->grpc();

// Enqueue via gRPC
$job = $grpc->queue->enqueue([
    'queueName' => 'emails',
    'payload' => ['to' => 'user@example.com'],
]);

// Register worker
$worker = $grpc->workers->register([
    'queueName' => 'emails',
    'hostname' => gethostname(),
    'maxConcurrency' => 10,
]);

// Dequeue and process
$result = $grpc->queue->dequeue([
    'queueName' => 'emails',
    'workerId' => $worker['workerId'],
    'batchSize' => 10,
]);

foreach ($result['jobs'] ?? [] as $job) {
    // Process job...
    $grpc->queue->complete([
        'jobId' => $job['id'],
        'workerId' => $worker['workerId'],
        'leaseId' => $job['leaseId'], // required to settle the job
        'result' => ['success' => true],
    ]);
}
```

### Features

- **PHP 8.2+** - Modern PHP with readonly properties and type hints
- **PSR-Compliant** - Works with any PSR-compatible HTTP client and logger
- **Worker Runtime** - Built-in job processing with concurrency control and graceful shutdown
- **gRPC Support** - Optional high-performance gRPC client (requires ext-grpc)
- **Real-time Events** - WebSocket and SSE support
- **Resilience** - Retry logic with exponential backoff and circuit breaker
- **Framework Agnostic** - Works with Laravel, Symfony, or vanilla PHP
- **Webhook Ingestion** - Validate GitHub, Stripe, and custom webhooks

### Documentation

- [GitHub Repository](https://github.com/spooled-cloud/spooled-sdk-php)
- [Packagist Package](https://packagist.org/packages/spooled-cloud/spooled)
- [Full Documentation](https://github.com/spooled-cloud/spooled-sdk-php/tree/main/docs)
- [Code Examples](https://github.com/spooled-cloud/spooled-sdk-php/tree/main/examples)

---

## REST API

For languages without an official SDK, use the REST API directly.

### Base URL

```
https://api.spooled.cloud
```

### Authentication

```bash
Authorization: Bearer sp_live_YOUR_API_KEY
```

### Example: Enqueue Job

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "queue_name": "emails",
    "payload": {"to": "user@example.com"},
    "max_retries": 3
  }'
```

### Example: Claim Jobs

Choose a `worker_id` of your own and use the same one to settle the job.

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs/claim \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"queue_name": "emails", "worker_id": "worker-7f3a", "limit": 10}'
```

### Example: Complete Job

```bash
curl -X POST https://api.spooled.cloud/api/v1/jobs/job_xxx/complete \
  -H "Authorization: Bearer sp_live_YOUR_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{"worker_id": "worker-7f3a", "lease_id": "lease_from_claim", "result": {"sent": true}}'
```

See [API Usage Guide](./api-usage.md) for complete documentation.

---

## gRPC API

For high-throughput workers, use the gRPC API.

### Connection

```
# Spooled Cloud (TLS over 443)
grpc.spooled.cloud:443

# Self-hosted / local (default)
localhost:50051
```

### Proto File

Download from: `https://github.com/spooled-cloud/spooled-backend/blob/main/proto/spooled.proto`

### Services

```protobuf
service QueueService {
  rpc Enqueue(EnqueueRequest) returns (EnqueueResponse);
  rpc Dequeue(DequeueRequest) returns (DequeueResponse);
  rpc Complete(CompleteRequest) returns (CompleteResponse);
  rpc Fail(FailRequest) returns (FailResponse);
  rpc RenewLease(RenewLeaseRequest) returns (RenewLeaseResponse);
  rpc Release(ReleaseRequest) returns (ReleaseResponse);
  rpc GetJob(GetJobRequest) returns (GetJobResponse);
  rpc GetQueueStats(GetQueueStatsRequest) returns (GetQueueStatsResponse);
  
  // Streaming
  rpc StreamJobs(StreamJobsRequest) returns (stream Job);
  rpc ProcessJobs(stream ProcessRequest) returns (stream ProcessResponse);
}

service WorkerService {
  rpc Register(RegisterWorkerRequest) returns (RegisterWorkerResponse);
  rpc Heartbeat(HeartbeatRequest) returns (HeartbeatResponse);
  rpc Deregister(DeregisterRequest) returns (DeregisterResponse);
}
```

### Example with grpcurl

```bash
# List services
grpcurl -plaintext localhost:50051 list

# (Spooled Cloud) List services
grpcurl grpc.spooled.cloud:443 list

# Enqueue job
grpcurl -plaintext \
  -H "x-api-key: sp_live_xxx" \
  -d '{"queue_name": "emails", "payload": {"to": "user@example.com"}}' \
  localhost:50051 spooled.v1.QueueService/Enqueue

# (Spooled Cloud) Enqueue job
grpcurl \
  -H "x-api-key: sp_live_xxx" \
  -d '{"queue_name": "emails", "payload": {"to": "user@example.com"}}' \
  grpc.spooled.cloud:443 spooled.v1.QueueService/Enqueue

# Stream jobs
grpcurl -plaintext \
  -H "x-api-key: sp_live_xxx" \
  -d '{"queue_name": "emails", "worker_id": "w1"}' \
  localhost:50051 spooled.v1.QueueService/StreamJobs

# (Spooled Cloud) Stream jobs
grpcurl \
  -H "x-api-key: sp_live_xxx" \
  -d '{"queue_name": "emails", "worker_id": "w1"}' \
  grpc.spooled.cloud:443 spooled.v1.QueueService/StreamJobs
```

See [gRPC Server Guide](./grpc-server.md) for complete documentation.

---

## SDK Features Comparison

| Feature | Node.js | Python | Go | PHP | REST | gRPC |
|---------|---------|--------|-----|-----|------|------|
| Enqueue jobs | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| Bulk enqueue | ✅ | ✅ | ✅ | ✅ | ✅ | ❌ |
| Worker class | ✅ | ✅ | ✅ | ✅ | DIY | DIY |
| gRPC streaming | ✅ | ✅ | ✅ | ✅ | ❌ | ✅ |
| Auto retry | ✅ | ✅ | ✅ | ✅ | DIY | DIY |
| Type safety | ✅ | ✅ | ✅ | ✅ | ❌ | ✅ |
| Circuit breaker | ✅ | ✅ | ✅ | ✅ | DIY | DIY |
| Realtime (WS/SSE) | ✅ | ✅ | ✅ | ✅ | DIY | DIY |

---

## Best Practices

### 1. Use Environment Variables

```bash
# .env
SPOOLED_API_KEY=sp_live_xxxxx
SPOOLED_BASE_URL=https://api.spooled.cloud
```

### 2. Handle Errors Gracefully

```typescript
import { RateLimitError, ValidationError } from '@spooled/sdk';

try {
  const job = await client.jobs.create({ queueName: 'emails', payload: {} });
} catch (error) {
  if (error instanceof RateLimitError) {
    await delay((error.getRetryAfter() ?? 1) * 1000);
    // Retry
  } else if (error instanceof ValidationError) {
    console.error('Invalid request:', error.message, error.details);
  } else {
    throw error;
  }
}
```

### 3. Use Typed Payloads

```typescript
interface EmailPayload extends Record<string, string> {
  to: string;
  subject: string;
  template: string;
}

const payload: EmailPayload = { to: 'user@example.com', subject: 'Welcome!', template: 'welcome' };
const job = await client.jobs.create({ queueName: 'emails', payload });
```

### 4. Configure Timeouts

```typescript
const client = new SpooledClient({
  apiKey: process.env.SPOOLED_API_KEY!,
  timeout: 30000,  // 30 seconds
  retries: 3
});
```

---

## Next Steps

- [Quickstart](./quickstart.md) — Get started in 5 minutes
- [Jobs Guide](./jobs.md) — Job creation and processing
- [Workers Guide](./workers.md) — Building production workers
- [API Reference](./api-usage.md) — Complete API documentation
