# Changelog

All notable changes to `spooled-backend` are documented here.

Format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/).  
Versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

## [0.1.138] - 2026-12-25

### Changed

- **A first payment by bank debit that fails ends the purchase at once.** A customer who had a subscription before gets the plan before the debit arrives, and kept it after the debit had failed for as long as Stripe tried again. Now
  the subscription is cancelled on `checkout.session.async_payment_failed`, and the organization is back on the free plan. One that is on another subscription, or on a plan an operator set, keeps that. Whoever has paid in another way
  since keeps everything: Stripe is asked before anything is cancelled. Failed renewals are treated as before. The Stripe endpoint has to send that event; see "Billing Webhook Security" in the operations guide.

## [0.1.137] - 2026-12-25

### Changed

- **A result larger than 64 KiB is left out of the realtime event `job.completed`** (WebSocket and SSE). The event then has `result_omitted: true`, and `GET /jobs/{id}` has the result. Every open stream gets a copy of an event.
  Webhooks carry the whole result as before.
- **What waits for a client that reads too slowly is limited.** When 4 MiB of events wait for it, its stream ends like one whose event channel closed, and the client connects again. The server kept them all in memory.

### Fixed

- **Webhook events are no longer lost when many jobs change at once.** When the server cancelled the jobs that waited for a failed or deleted one, dead-lettered the jobs of lost workers, or a purge or the deletion of a queue
  cancelled dependents, the events and completion webhooks beyond about 1,000 at a time were dropped. They now wait up to 15 seconds for their turn to be stored, and take no places from the events of single requests.
- **An enqueue whose caller hung up no longer uses up the daily quota.** When the connection was closed, or the request ran into its timeout, before the job was stored, the job did not exist but still counted for the day; a bulk
  request lost its whole number. The request is now worked on to its end: `POST /jobs`, `/jobs/bulk`, `/workflows`, `/schedules/{id}/trigger`, incoming webhooks and gRPC `Enqueue`. Repeat a request that got no answer with the same
  idempotency key, and it creates nothing twice.
- **A job is announced although its caller hung up**, now also when it was created, retried or cancelled: by an enqueue, a retry of the job, the dead-letter queue or the workflow, a purge, or the cancel of a workflow. 0.1.136 did this
  for the reports of workers and the cancel of a job.
- **A bank debit that settles late no longer replaces a newer purchase.** A customer who chose a plan by bank debit and bought another one by card before the debit arrived was put back on the first one, and the newer
  subscription was cancelled. Now the subscription that was bought last stays. The log names the payment of the older one, which is not refunded by itself.
- **An API key that is switched on again works at once.** When it had been used while it was off, it was refused for up to a minute more.
- **A code for a billing address stays good** when it is refused only because others used up the tries for that address. Each refusal counted against the code, and after five of them it was dead.

## [0.1.136] - 2026-12-24

### Changed

- **A database that takes no changes answers 503, not 500.** During a failover (read-only), when it is out of space or connections, or when no connection was free in time, the API answers `SERVICE_UNAVAILABLE` with
  `Retry-After: 5`, and gRPC `UNAVAILABLE`. It answered 500, which a worker takes for a verdict on its job after a few tries: a finished job was then run again.
- **Guessing a sign-in code is also limited per day:** 300 wrong codes for one address from networks that never signed in with it. There were only limits per hour, which left a patient guesser almost 3000 tries a day. A network
  that has signed in with the address before is not affected.

### Fixed

- **A job is announced although its worker hung up.** When a worker closed the connection, or gave up waiting, just after its job was completed, failed or cancelled, the job kept that state but no webhook, event or cache heard of
  it. Over REST and gRPC the call is now worked on to its end.
- **"Run now" of a paused schedule and its "resume"** could wait for each other when nothing else was in the queue of the schedule. One of the two then answered 500.
- **A bought plan replaces the one an operator set before the purchase** also when Stripe reports the subscription before the checkout. The customer paid for one plan and stayed on the other until an operator stepped in. A plan
  that an operator sets after the purchase stays.
- **The `completion_webhook` of a job is no longer called after its organization was deleted.** One that had failed before was still repeated for up to half an hour.

## [0.1.135] - 2026-12-24

### Added

- **The webhook event `workflow.cancelled`:** once for every workflow that was cancelled, by a request or because one of its steps was. Its data is that of `workflow.failed` with the status `cancelled`. Only `workflow.completed`
  and `workflow.failed` existed, so whoever waited for the end of a workflow never heard of a cancelled one.
- **`GET /workers` has pages:** `limit` (100 by default and at most), `offset` and the header `X-Has-More`, as `GET /queues` has them. Workers that report come first, in an order that stays the same between two pages. The
  answer had the 100 workers with the newest heartbeats, and nothing said that there were more.
- **`last_run_status` of a schedule** in `GET /schedules` and `GET /schedules/{id}`: `running`, `success`, `failed`, or `null` when it never ran or its last job was deleted.
- **`updated_at` in the jobs of `GET /jobs`**, and `workers.offline` in `GET /dashboard`.
- **Two mails about things nobody should miss.** The old address hears when the login address of an organization changes, and the login address hears when a webhook was switched off because its deliveries kept failing.
  Neither is sent without a mail provider.

### Changed

- **Changing the plan through a checkout credits the unused time.** The old subscription was cancelled without anything for the rest of its month. Now that rest is credited to the balance of the same Stripe customer and pays
  for the next invoices. Only a period that was paid in full through Stripe, and not refunded or disputed, is credited; there is no payout. See "Changing the plan through a checkout" in the operations guide.
- **A Stripe Payment Link names its organization in its metadata** (`spooled_org_id`, set in Stripe) and then links like a checkout. A `client_reference_id` in the address of the link together with the email of the payer
  is no longer enough: both are typed by the visitor. A payment that names no organization changes nothing, and the log says how to link it by hand.
- **The queues on the dashboard** are the paused ones, then the ones with the most pending and processing jobs. After the paused ones they were sorted by name, and the list ends at 20, so a busy queue could be missing.
- **A worker that vanished frees its place under the plan's worker limit after 90 seconds**, not two minutes. A restart under the same `worker_id` never had to wait.
- **`JSON_LOGS=false` writes a log to read.** The setting was accepted and did nothing. Without it the log stays JSON.
- **Prometheus 3.13.5 and Grafana 12.4.15** in the Compose files, from 2.48 and 10.2. Prometheus 3 reads the data of 2.48, but 2.48 cannot read it afterwards: back up the volume `prometheus_data` if you may want to go back.
- **Less to write for every job:** two indexes that no statement needed are gone, a dead-lettered job is no longer copied into the table `dead_letter_queue`, which nothing read, and a claim of many jobs writes their history
  in one statement. The table itself stays, empty.

### Removed

- `WORKER_FALLBACK_POLL_INTERVAL_SECS`, which did nothing. It may stay in a configuration.

### Fixed

- **Servers that started together could wait for each other for ten minutes.** One ran the migrations and the others asked for their turn, each in a transaction that stayed open. An index build that looked at the moment of such
  an ask then waited for the end of that transaction, until the waiting server gave up. Every ask is now a transaction of its own, and a server of 0.1.134 that holds up a build this way is sent away: its start ends with an
  error, and the next one waits or finds everything done.
- **`POST /billing/portal` on a server without Stripe, or while Stripe does not answer,** is `503`, as for the checkout. It was `500`.
- **Many requests with one API key at the moment its cache entry ended** each ran the slow check of the key. They share one.
- **A stop of the server waited ten seconds for a client that watches the gRPC health.** The watch now ends after it has reported `NOT_SERVING`.
- **A retry that lost a deadlock while it waited for the job limit** answered `500`. It runs again, and when it keeps losing the answer is `429` with `Retry-After`.
- **A request with an old API key that had waited long behind another one** could run into the request timeout (`408`). It is answered `503` with `Retry-After`.

## [0.1.134] - 2026-12-24

### Added

- **A worker can give a job back:** `POST /jobs/{id}/release` and gRPC `Release` with `worker_id` and `lease_id`. The job is `pending` again at once, in its old place, and no retry is counted. A worker that stopped had to fail the job, which
  cost a retry and a backoff, or leave it until its lease ended.

### Changed

- **A production server refuses requests while its Redis is down**, unless `RATE_LIMIT_FAIL_CLOSED=false` says otherwise. The default was `false`: every rate limit was off for as long as Redis did not answer, the ones
  on login codes and on guessing the admin key included. The new default is `true` when `REDIS_URL` is set and `RUST_ENV` is not `development`, and `docker-compose.prod.yml` sets it too. The answer is `429` with
  `Retry-After: 5` (gRPC `RESOURCE_EXHAUSTED`). That holds for everything that brings in work or reads it, the dashboard and the admin API included, while `/health/ready` stays `200`. Reports of workers on the jobs
  they hold (`complete`, `fail`, `release`, heartbeats, also over gRPC) and the events Stripe sends are answered as usual, so running jobs finish and do not run twice. An install without `REDIS_URL` works as before. **A private
  install that should rather go on without limits sets `false`.**
- **The database refuses values the server never writes:** checks on the status of workflows and schedule runs, the dependency mode of jobs, and the priority and timeout of schedules. A row that does not fit, because
  somebody changed it by hand, leaves its check out with a warning.
- **Realtime events are sent without holding up the request.** A bulk enqueue waited for a round trip to Redis per job, and every request for half a second per event while Redis hung. One queue per server now sends them,
  in order.
- **More realtime events of the same kinds.** A completed job sends `job.status` before `job.completed`, a claimed one `job.status` with `processing`. `worker.heartbeat` is sent when the status of a worker changes, not for
  every heartbeat.
- **Schedules:** `POST /schedules/{id}/trigger` answers `404` for a schedule outside the key's queues, as every other call does (it was a `403`). `tags` and `metadata` of a schedule may have 64 KB each, as the tags of a job.
- **Behind a proxy `TRUSTED_CLIENT_IP_HEADER` has to be set. Set it before you upgrade:** `CF-Connecting-IP` behind Cloudflare (also through `cloudflared`), `X-Real-IP` behind nginx, Traefik or ingress-nginx. Without
  it the address of the connection counts, so all clients of a proxy share one rate limit and one limit on sign-in codes. Until now `CF-Connecting-IP` and `X-Real-IP` were read without a setting from a proxy in a
  private network. nginx and most others pass the first one on as the client sent it, so a client could choose its own limits: the ones on sign-in codes, on failed keys and on guessing the admin key included. A value
  that is no address is ignored now (it counted as a client of its own), `X-Forwarded-For` is read over all its lines, and the server logs a warning when requests come through a proxy that is not named. The Kubernetes
  manifests set `X-Real-IP`; the operations guide lists what to set where.

### Fixed

- **A claim no longer reads jobs that nobody can take yet.** Jobs scheduled for later, retries in their backoff and blocked workflow steps stood at the head of the claim's index, and every poll of every worker
  read all of them: 7,300 pages (38 ms) with 100,000 jobs scheduled for the next day, now 10 pages (under 1 ms). The order of a queue is unchanged, except that a delayed job may let jobs that already wait go
  first until the server has activated it: normally within a second, later when very many jobs become due at once. REST and gRPC claims now share one statement, and the jobs of one claim come back in the order of the queue.
- **Many delayed jobs due at the same moment no longer hold up everything else.** The scheduler moved them in one statement: with 100,000 jobs it ran for seconds, no worker got one of them until it ended, and cron
  schedules and lost leases waited. It now takes 1,000 at a time and looks every second instead of every five. Lost leases are recovered in batches too.
- **Deleting a large queue or organization finishes.** `DELETE /queues/{name}?delete_jobs=true` and the deletion of an organization removed all rows in one transaction inside the request. From some hundred
  thousand jobs on (fewer on a slow host) it was cut off after 30 seconds with a `408`, everything was rolled back, and a repeat did the same again; a hard-deleted organization was left with its Stripe
  subscription cancelled and its data in place. Above 5,000 jobs the queue is now paused, or the organization retired, at once, and the rows go in batches. The answer is a `204` when that takes less than
  10 seconds, else a `202`, and the rest goes in the background. A deletion whose server stops is taken up by the next one (new table `pending_deletions`). Jobs enqueued after the request are kept.
- **What is being deleted stays deleted.** While the rows of a large deletion go in batches, a queue could be resumed, and workers then ran jobs that vanished under them; an organization could be restored by the admin API and was
  deleted a minute later all the same. Resuming such a queue, or enabling it through its configuration, is a `409`, no claim takes a job of it, and restoring such an organization is a `409`. `GET /admin/organizations/{id}` shows
  `"deleting": true`.
- **The deletion of a large queue or organization that does not finish is visible:** `spooled_pending_deletion_age_seconds`, with an alert in `docker/prometheus/spooled-rules.yml`.
- **An enqueue costs the same behind any backlog.** The check of the plan's limits counted all active jobs, queues, workers, keys and workflows of the organization on every enqueue, also on plans without limits:
  about 0.1 s of CPU with 100,000 waiting jobs. It now counts only what the plan limits, and stops soon after the limit. The `current` of a refused enqueue is therefore at most 1,000 above `limit`;
  `GET /organizations/usage` has the exact number.
- **Requests of one organization can no longer use up the database connections while they wait for each other.** Enqueues of an organization with an active-jobs limit take turns for a moment. One that has waited for
  3 seconds is now answered `429 RATE_LIMIT_EXCEEDED` with `Retry-After: 1` (gRPC `RESOURCE_EXHAUSTED`); nothing was enqueued, and the daily quota is given back.
- **A retry that meets a deadlock is repeated by the server**, as a completion is: the retry of a job, of the dead-letter queue and of a workflow.
- **Every queue is listed.** `GET /queues` stopped at 100 before it looked for the queues of the key, so a key for one queue could get an empty list, and it left out queues that only a schedule uses, which count against the plan's
  limit. It has `limit`, `offset` and `X-Has-More` now, and `GET /queues/{name}` finds such a queue.
- **A queue is paused the same way, whoever does it.** `PUT /queues/{name}/config` with `enabled` left `paused` and its reason behind and sent no `queue.paused` or `queue.resumed`; a resume of a queue that was not paused sent one. A pause
  reason longer than 500 characters is a `400`. A queue whose name has more than 100 bytes, but not characters, can be read, configured and paused. `"rate_limit": null` removes the limit. The queue statistics have `scheduled_jobs`: a queue whose jobs all waited out a
  backoff showed nothing.
- **A worker id works in every organization.** Ids were unique over all customers: once one of them ran an example with `worker-1`, everybody else got a `409` for that id, for as long as the worker existed and a week longer, and a
  free account could reserve names. Every organization has its own ids now, over REST and gRPC. Nothing changes for clients. While an upgrade is running, a server of 0.1.133 goes on refusing the ids that another organization uses.
- **A heartbeat cannot take a worker past the plan's limit,** and one without a `status` no longer ends a drain or hides `degraded` (REST; gRPC kept them).
- **A workflow that lost a step does not end `completed`.** Its outcome was counted from the steps that were left. After a purge of the dead-letter queue the failed step was gone and the workflow had succeeded; the same when the last
  steps went with their queue, or expired before they ran, and `workflow.completed` was sent. A workflow with no step left stayed open for ever and kept its place under the plan's limit. Deleted steps are counted now (new
  table `workflow_lost_steps`): the workflow ends `failed` or `cancelled`, `progress` adds up to `total`, and retention no longer removes completed steps while their workflow exists.
- **A step of a cancelled workflow is not run again.** Cancelling leaves a running step to its worker, but when that attempt failed, or its worker was lost, the step went back into the queue, up to its last retry. It is `cancelled` now,
  over REST and gRPC, with a `job.cancelled` webhook (`reason: workflow_cancelled`). A manual or bulk retry in the same moment as the cancel cannot leave a waiting step behind either.
- **A workflow is `running` from its first claim on,** not up to 10 seconds later, and the counters of a cancelled one follow the steps that were still running.
- **A workflow may be as large as a bulk enqueue.** `POST /workflows` stopped at 2 MB, although a plan allows more steps of its payload size than fit into that. It takes up to 32 MB now, as `POST /jobs/bulk` does.
- **`POST /jobs/{id}/dependencies` refuses a job that no longer waits** with a `409`. It answered `200` with `dependencies_met: false` for a job that was running or had ended.
- **A key for some queues sees only workflows of these queues.** Once the jobs of a workflow were deleted, every key of the organization could list, read and cancel it.
- **Small corrections in the same places:** `GET /workflows?status=` with an unknown value is a `400` instead of the whole list, and the list has `X-Has-More`. A dead-letter purge with a limit takes the oldest jobs first and is repeated
  after a deadlock. A workflow retry removes the dead-letter copies of the steps it brings back. Deleting a job no longer makes its finished children young again (`updated_at`, by which failures of the last day, `older_than` and
  retention count). Every job cancelled because of a deleted one has a `cancelled` entry in its history.
- **Every due schedule fires, whoever else has many.** One pass took a hundred due schedules of all organizations, in no order, every ten seconds. Beyond that the same ones were left out again and again: with 900 schedules of one
  organization in the same minute, those of others never ran, without a failed run or a message. A pass now goes on until nothing is due, takes one schedule of every organization in turn, and fires four side by side.
- **A schedule can run every second.** An expression with seconds was accepted and ran at most every ten seconds; `*/5 * * * * *` made half of its jobs. The server looks every second now, beside its other tasks.
- **Saving or resuming a schedule no longer drops the run that is due.** An update that sent `cron_expression` or `timezone`, changed or not, and a resume of a schedule that was not paused counted the next run from that moment.
  A form that was saved a few seconds after nine o'clock cost the job of that day.
- **A schedule cannot pass the plan's active-jobs limit** beside an enqueue that takes the last place, and a refused run cannot undo a change that was saved in the same moment. The job, its place in the limits, the run and the next
  time are one transaction, over cron and for `POST /schedules/{id}/trigger`; a failure leaves neither a used-up quota nor a job without a run in the history.
- **`PUT /schedules/{id}` moves a schedule to another queue.** `queue_name`, which the SDKs send, was ignored with a `200`. The key's queues and the plan's queue limit apply, as for a new schedule.
- **A schedule at a time that the clock skips runs that day.** When the clock went forward, `30 2 * * *` did not run, and a yearly schedule on that date lost its year. It runs right after the gap now, once, as in cron. A time that
  comes twice still runs once.
- **Retention reads only what is due.** Every five minutes it read each finished job and each history row of every organization (10 s with 600,000 jobs and 1.5 million history rows, now 1 ms when nothing is due), and
  cron schedules, delayed jobs and lost leases waited meanwhile. It now runs beside them, and an error in the sweep of expired retries no longer skips it.
- **Retention reaches every organization in every pass.** The first one with a full batch of old jobs got each pass for itself; as long as it finished more jobs than a pass removed, nothing of the others was ever deleted. A pass now
  goes on until nothing is due, for up to 20 seconds per kind of data, and an error in one kind does not stop the others.
- **`SPOOLED_PLAN_<TIER>_JOB_RETENTION_DAYS` and `..._HISTORY_RETENTION_DAYS` are applied,** also inside the JSON forms. The usage of an organization showed the value, and its data was deleted at the built-in age all the same: with
  `SPOOLED_PLAN_FREE_JOB_RETENTION_DAYS=30` finished jobs were gone after 3 days. The server logs the days of every plan at its start. **Check these settings before you upgrade:** a value below the built-in one now deletes
  earlier.
- **Every change of a job and of a worker reaches the realtime streams.** Only some REST calls sent events. Jobs run over gRPC, made by a workflow, a schedule or an inbound webhook, claims, lost leases and
  workers sent none, so a dashboard or listener on `/ws` or `/events` saw nothing of them. All of them now go through one place, with the events and names the clients already know: `job.created`, `job.status`,
  `job.completed`, `job.failed`, `worker.registered`, `worker.heartbeat`, `worker.deregistered`. The table with every event and its fields is in the API usage guide and in `docs/openapi.yaml`.
- **A restart no longer loses webhooks.** Events waited in memory: every deploy dropped the ones that were queued, on their way or waiting for a retry, without a trace. A delivery is stored before it is sent now, and any server goes on
  with it. The five attempts are spread over half an hour (10 seconds, 1, 5 and 25 minutes apart) instead of 15 seconds. **Delivery is at least once, so the same one can arrive twice;** the `id` in the body is the same on every attempt. The
  `completion_webhook` of a job, which had a single attempt, is stored and repeated in the same way. `GET /outgoing-webhooks/{id}/deliveries` shows `next_attempt_at`, and a delivery that nobody has answered yet as `pending`.
- **A webhook is no longer switched off by a short outage.** Twenty events that failed while a receiver restarted, within 15 seconds on a busy one, disabled it until somebody noticed. It takes at least 20 failed deliveries in a row over at
  least 24 hours now, and the new field `disabled_reason` says since when and with what error.
- **A manual retry of a delivery no longer ends the automatic ones,** and a client that hangs up during the retry no longer leaves the delivery blocked for two minutes.
- **Small corrections of outgoing webhooks:** the test sends the envelope of a real delivery (`id`, `created_at`, `data`) beside the fields it had, and is not signed with an empty secret. `PUT` refuses an empty list of events, counts the length
  of a secret in characters, and two changes at the same time no longer undo each other. `delivered_at` is set by a success only.
- **Cancelling a workflow sends `job.cancelled` for each of its steps,** as cancelling a job does, and so does the server when it cancels a job because the one it waited for was deleted. An integration that mirrors jobs
  from the webhooks kept them open for ever. Dependents that a retry brings back send `job.retried`.
- **A socket that removes its last subscription gets nothing,** instead of every event of the organization. The same for a socket that asked only for queues outside its key's scope.
- **An event right after connecting is no longer lost.** `/ws` and `/events` answered before the server listened for events.
- **Filters that match nothing are refused.** `?events=job.finished`, `?queue=` and the like opened a stream that stayed silent; they answer `400` and say which names there are. `job.status_changed`, the name the SDKs
  use, now works in `events=`, `queue=*` is every queue, and `queues=a,b`, which the guide had always shown, does what it says. `worker_id` keeps the events of one worker.
- **`GET /events?job_id=` answers `404` for a job that does not exist,** as `/events/jobs/{id}` does. The stream stayed open for ever. A job of another organization, or in a queue the key may not see, gives the same answer.
- **One open stream no longer delays every stop of the server by 30 seconds.** WebSockets close with `1001`, SSE streams end, and `StreamJobs` and `ProcessJobs` end with `UNAVAILABLE` as soon as the server stops, so
  clients connect again at once. Job streams went on claiming jobs until the end.
- **A client that stops reading is disconnected.** It kept its connection, and one to Redis, past the expiry of its token, a revoked key and the maximum age, and no longer counted as one of the organization's 100.
- **Nobody can keep the owner of an address from signing in by email.** An address had five codes an hour for everybody together, so five requests by anyone, or by any organization that entered the address as its
  billing email, closed the sign-in of its owner for the rest of the hour, again and again. Twenty wrong codes from a few networks did the same for ten minutes, and without Redis five were enough. Asking for codes and
  typing them is now limited per client network; what others do does not count. There is one valid code per address: asking again mails the same code and gives it ten more minutes, so nobody can end the code somebody
  else has just received. Guessing from many networks is still limited per address (120 wrong codes an hour, compared with one code instead of up to five); a network that has signed in with the address before is not
  held up by that. The limits are counted in the database (new table `sign_in_counts`), so they hold without Redis and over several servers.
- **Confirming a billing email has limits of its own:** five codes an hour per organization and ten per client. It used up the sign-in codes of the address, and one organization could send mails to any number of
  addresses.
- **Many processes can sign in with one API key.** `POST /auth/login` counted successful logins too, and each one started the minute again: from the sixth process on, or for a job that logs in every 50 seconds, a valid
  key got a `429`. Only failed logins with the same key are counted now (five a minute), and the `429` carries `Retry-After`.
- **Creating keys no longer holds up checking them.** Hashing the key of a new organization or a new API key waited in the same queue as the check of every key that is not in the cache. In open registration 80 requests
  without a credential made every other customer wait for 14 seconds. New keys have places of their own now. When too many wait, `POST /organizations`, `POST /api-keys` and the sign-up answer `503 SERVICE_UNAVAILABLE`
  with `Retry-After: 5` instead of timing out, and a check that gets no place for 10 seconds does the same. A reached key limit and a slug that is taken are answered before the hash, and signing in by email never waits
  for new keys.
- **A change of an API key writes only what was sent.** `PUT /api-keys/{id}` wrote back the whole key as it had read it. A key that was revoked, or restricted to fewer queues, while somebody renamed it was active, or
  unrestricted, again.
- **The rate limit and the expiry of an API key can be changed and removed.** `PUT /api-keys/{id}` ignored `rate_limit: null` and had no `expires_at`, both with a `200`.
- **The key behind email sign-in keeps its rights.** Its queues, limit and expiry could be changed like those of any other key. Every later sign-in by email then got a dashboard that could not manage the organization,
  and could not undo the change either. Such a change is a `400` now; the key can still be renamed and switched off. An organization that is in that state gets a new key at the next sign-in.
- **A session token counts for the organization of its key only**, and a renewed session follows its key: `POST /auth/refresh` gives the key's current queues, not those of the first login, and refuses a token whose
  organization is deleted. `claims.queues` of `POST /auth/validate` are the current ones too. Sessions that are signed in stay signed in.
- **The inbound webhook token is only made by the server.** `settings.webhook_token` in `PUT /organizations/{id}` and `PATCH /admin/organizations/{id}` replaced it: an empty one opened the ingestion route to everybody,
  and a client that wrote back settings it had read before a rotation brought the old token back. The value is ignored now, an empty stored token is refused as if there were none, and the next change of the settings
  replaces it.
- **The placeholder of the Kubernetes secret template is no longer accepted as a JWT secret.** `CHANGE_ME_GENERATE_WITH_openssl_rand_base64_32` is long enough to pass the checks at start, so an install that kept it
  signed its sessions with a value everybody can read. With `RUST_ENV` production or staging the server now refuses to start with it, as with other weak values.
- **A worker's key no longer reads the billing account.** `GET /organizations/{id}` gave a key that is restricted to queues the billing email and the Stripe ids, which `GET /billing/status` refuses it. They are null now.
- **A checkout that is paid for a deleted organization no longer goes on charging.** Stripe keeps a checkout page open for up to 24 hours. If the organization was deleted meanwhile, the payment was acknowledged and its
  subscription charged the customer every period for nothing. Deleting an organization now closes its open checkout pages, and a subscription that is bought all the same, also while the deletion is running, is
  cancelled. The payment itself is not refunded: the error log names the session and the subscription. Only sessions this server created since this version are cancelled (new table `stripe_checkout_sessions`), so
  another install on the same Stripe account is left alone.
- **A checkout that arrives late is no longer lost.** When an event of the old subscription was applied first (a renewal, a change in the portal), the paid checkout counted as outdated: the organization stayed on its
  old plan and paid for both. The subscription that was bought last now stays, and the other one is cancelled. A newer attempt whose first payment failed does not count as bought.
- **Only one checkout page of an organization can be paid.** Two open pages could both be paid, and one of the two subscriptions was then cancelled without a refund. A new page closes the ones before it, and a paid one
  closes the rest.
- **Stripe events that arrive in another order end in the right plan.** Events carry whole seconds, and of two events of one second the one that arrived last won. A cancelled organization could get its paid plan back for good,
  and a paid one could read as "payment not completed" and be sold the plan again. A subscription that has ended is now never attached again (new table `stripe_ended_subscriptions`), one that was paid never becomes
  `incomplete`, and two different events of the same second are settled by asking Stripe. An answer from Stripe no longer overwrites an event that was applied while it was on its way.
- **A plan an operator sets stays.** The next Stripe event (a renewal, a new card) put an organization with a subscription back on the plan it pays for. `plan_tier` in `PATCH /admin/organizations/{id}` now holds until
  it is the plan the subscription pays for, another subscription is linked, or the organization buys a plan through checkout (new table `operator_plans`). What the subscription pays for is read from Stripe at that
  moment; when Stripe cannot be asked, the answer is a `503` and nothing changes. **Plans set by hand before this version:** `enterprise` is recognized, because no price stands for it. A `starter` or `pro` plan that
  you gave an organization by hand has to be sent once more after the upgrade (`PATCH` with the same `plan_tier`). An attempt to pay that never succeeded no longer takes any plan away. `POST /billing/checkout` answers
  `409` for such a paid plan.
- **A legacy Payment Link can no longer replace a paid plan set by an operator.** Whoever knew the organization's id and typed its billing address could put it on the plan of the link, or end its plan with a cancellation.
- **An `unpaid` subscription is still known.** Its id was dropped, so a deletion or a new checkout did not cancel it, and the customer was not sent to the portal to pay the open invoice. `stripe_subscription_id` now stays
  set with the status `unpaid`; the plan is `free` as before.
- **A first payment that fails is reported as unpaid, not as overdue.** `invoice.payment_failed` turned `incomplete` into `past_due`, and the dead subscription stayed linked until it expired at Stripe.
- **A failed payment that is reported late no longer shows a paid subscription as `past_due`.** Stripe is asked for its state.
- **Stripe events of customers this server does not know are asked for again for an hour, not for a day.** On a Stripe account that serves other products too, every event of theirs was refused for 24 hours.
- **One verified billing email belongs to one organization.** Two signups or confirmations at the same moment could both succeed. Email login then always opened the older organization, and the other could be reached with its
  API keys only. A unique index now decides, and the second request gets a `409`. Where two organizations share an address already, the migration leaves it with the one email login opens; the others keep it as an unverified
  contact address.
- **A change by an operator no longer writes back what it read before.** `PATCH /admin/organizations/{id}` wrote every column, so a Stripe event or a settings change that landed in between was undone.
- **A change of an organization no longer undoes another one.** `PUT /organizations/{id}` wrote back the settings it had read, so a rename could bring back the webhook token that was just replaced; the regeneration of the
  token undid a settings change in the same way.
- **An API key made by an operator expires.** `POST /admin/organizations/{id}/api-keys` answered `201` and ignored `expires_at` and `rate_limit`, so a one-day support key worked for ever. Both are applied now, with the
  rules of `POST /api-keys`, and returned. `expires_at` needs a time zone (`Z` or an offset): a date without one is a `422` in the operator's route too.
- **Admin routes no longer ignore what they do not know.** An unknown field in the body of `POST` and `PATCH /admin/organizations` and of the key route is a `422 VALIDATION_ERROR`, and nothing is changed. That includes
  `stripe_subscription_status` in `PATCH`, which was documented and never had an effect: Stripe sets it. The fields that released SDKs offer work: `name` when updating, `settings` and `custom_limits` when creating.
  `is_active: false` is refused with the reason, because an organization cannot be suspended. An unknown `plan_tier` filter in the list is a `400` (it listed every organization), and a `billing_email` has to be an
  address.
- **The admin list of organizations answers `500` when it cannot read the usage**, not zeros. A member whose key has no queue list is an `owner`, as such a key may use every queue.
- **A payload limit above 1 MiB is refused** in `custom_limits`: it was stored and had no effect, because no request gets past that size. A higher value that is stored already keeps working as the maximum.
- **REST and gRPC calls count in the same rate limits.** Each had a window per API key and a bucket per organization of its own, so whoever used both got twice the limit of the key and of the plan.
- **gRPC names the time to wait.** `RESOURCE_EXHAUSTED` for a rate limit, or for an enqueue that waited too long, carries `retry-after` in its metadata, as the REST answer has it in the header. The Python SDK waited a
  minute without it.
- **A request that is cut off after 30 seconds gets a readable answer.** The `408` had no body, no CORS headers and no `X-Api-Version`, so a browser reported a CORS error. It is a JSON error like any other now. Every answer carries
  `X-Api-Version`, health checks and unknown routes included, and browsers may send and read the header.
- **Errors in a request body are named correctly.** A body over the limit of its route is a `413 PAYLOAD_TOO_LARGE` (it was `400 INVALID_JSON`), and valid JSON with a value that does not fit, for example a number out of range or an
  unknown variant, is a `422 VALIDATION_ERROR` like a missing field (it was `400 INVALID_JSON`, sometimes with "the body ends before the JSON value is complete").
- **Lists keep one order over all pages.** Workflows, outgoing webhooks and their deliveries, workers, schedule runs, members and the organizations of the admin API could repeat or skip rows that share a time or
  a name.
- **The dashboard reads each number once, and says so when it cannot.** `GET /dashboard` counted all jobs of the organization six times. A failed query showed an empty but healthy dashboard; it is a `500` now.
- **`spooled_job_max_age_seconds` is the age of jobs that could run.** It kept its last value when the queues were empty, and counted jobs scheduled for later, blocked workflow steps and paused queues, so the
  queue-age alerts fired with nothing wrong. `max_job_age_seconds` in the queue statistics (gRPC: `max_age_ms`) follows the same rule, except that a paused queue shows its age.
- **Settings are read in any case, and one that means nothing stops the start.** `GRPC_TLS_ENABLED=True` left gRPC in clear text, `ENABLE_HSTS=True` sent no header, `EMAIL_SIGNUP_ENABLED=TRUE` switched the signup off, and a
  misspelled `EMAIL_PROVIDER` or an unreadable `SMTP_PORT` was ignored without a word. Switches take `true`, `1`, `yes`, `on` and `false`, `0`, `no`, `off`; anything else ends the start with a message that names the setting.
- **A release that adds a column to a table no longer breaks the servers still running the version before it.** Statements read `SELECT *` and `RETURNING *`, and Postgres refuses a prepared statement whose
  result columns have changed. During a rolling upgrade every claim, job list and queue or schedule call of the old servers failed with a 500 until their connections were replaced, up to an hour, while
  `/health/ready` stayed green. Every statement now names its columns. This helps from this version on: see "Upgrading several servers from 0.1.133 or older" in the deployment guide.
- **Servers that start together no longer make each other fail.** On a release with a concurrent index build all but one could stop with `deadlock detected` and need a second start. They now take turns, also behind a
  connection pooler in transaction mode, where the migration lock could stay behind.
- **A server of an older version that starts during the upgrade no longer hangs both.** It waits for the migrations inside one statement, and an index build waits for every older statement: neither came up. The new server
  now cancels that start, which stops with an error and works when it is repeated.
- **Databases of releases before 0.1.61 can be upgraded.** Blank lines at the end of some migration files were removed after their release, so a newer server refused to start there with `migration ... was previously applied but
  has been modified`. The start accepts the files as they were and corrects the stored checksums.
- **A restart of the database or its pooler fails no request.** Every pooled connection it had closed was handed out once and answered a request with a `500`. A connection that was idle for a second is now tested
  before it is used.

### Removed

- In the library, functions of `middleware::security` that nothing called (`content_length_middleware`, `is_safe_string`, `is_valid_queue_name`, `is_valid_org_id`, `is_valid_job_id`, `sanitize_string`, `CorsConfig`, `MAX_CONTENT_LENGTH`).
- **Database objects that nothing used:** `process_due_schedules()`, `maintain_job_partitions()`, `archive_completed_jobs()`, `increment_job_completed()`, `increment_job_failed()`, the view `jobs_view`, and the table
  `jobs_archive` when it is empty, and `cleanup_expired_jobs()`,
  `cleanup_old_job_history()` and `cleanup_old_webhook_deliveries()`, which deleted without regard to the plan. In the library, the module `worker` and the parts of `QueueManager` that only it used.
- **Messages on Redis channels that nothing read:** `org:{id}:queue:{name}`, `...:control`, `org:{id}:workflow:{id}`, `org:{id}:job:{id}` and `org:{id}:workers`. Workers never waited for them.
  `WORKER_FALLBACK_POLL_INTERVAL_SECS` has no effect.

### Deployment and guides

- **Libraries and images are current:** all Rust crates within their compatible versions, the image is built with Rust 1.100 on Debian 13 (was 1.98 on Debian 12), PgBouncer 1.26.2 in the development compose file and the Kubernetes manifests.
  Seven crates that nothing used are gone, and the security check runs without exceptions.
- **The Kubernetes manifests start as shipped.** PgBouncer now listens on the port the Service and the probes use and serves the `spooled` database: the frozen `bitnamilegacy` image, which gets no security updates,
  is replaced by `edoburu/pgbouncer`, with the same Secret keys. The development overlay waits for `dev-pgbouncer` and uses an image tag that exists. Every entry of the ConfigMap reaches the server
  (the burst size, token lifetime, pool timeout and queue defaults were silently ignored). The production overlay no longer replaces the ingress host with a domain that is not ours.
- **The Secret template no longer holds a JWT secret that production mode accepts.** `jwt-secret` is empty, and the server does not start until it is filled in. If you applied the old template value, set a new
  secret: `openssl rand -hex 32`. Its host names are now those of the production overlay.
- **Grafana and pgAdmin no longer get the password `admin`.** `docker-compose.prod.yml` has no default for `GRAFANA_PASSWORD` and `PGADMIN_PASSWORD`: a new Grafana or pgAdmin does not start until it is set.
  An existing Grafana keeps the password it has; if that is `admin`, change it. pgAdmin now asks for a login; if an old `pgadmin_data` volume does not accept yours, remove the volume.
- **`scripts/verify_backup.sh` fails on a damaged dump** (it reported success with all rows missing) **and removes its test database**, which is a full copy of the data, also when the database is not on the default
  socket. It needs `psql` and `pg_restore`. `scripts/backup_database.sh` writes dumps that only their owner can read. The README has a section on backups.
- **The bundled Grafana shows the "Spooled Overview" dashboard** when the compose file runs from a clone. The Docker health check follows `PORT`. `cloudflared` and pgAdmin are pinned to a version.
- **`scripts/configure-cloudflare.sh` asks before it lowers the protection of a zone** (type its name; nothing changes otherwise) and no longer names our domain.
- **Images and releases are published only for commits that CI passed**, also for a tag, a published release or a manual run: push the commit first, wait for CI, then push the tag. CI now checks every compose
  file, every Kubernetes overlay and the shell scripts, builds the image of a pull request, and runs with read-only permissions.
- **The load tests measure what they say:** `SCENARIO=enqueue_only` only enqueues, the k6 script sends bodies the API accepts and measures claims, a missed target no longer stops the baseline script
  before its report, and `simple-load-test.sh` counts every request.
- **The guides match the server and the SDKs.** The SDK samples compile and run (Node, Python, Go, PHP worker and client calls), as does the first worker of the examples guide. The GitHub issue example no longer
  drops reopened issues and fails when the job is not accepted. Corrected: plan limits, the dead-letter and heartbeat shapes, PgBouncer settings and rate limits, runbook calls and variables that did not exist, gRPC ports.
  Removed: OpenTelemetry instructions (the server never read those settings) and a table of "community SDKs" whose packages do not exist.
- **`docs/openapi.yaml` describes what the server sends:** the answers of `POST /organizations`, `GET /workflows/{id}`, billing status and the admin routes, fields that can be `null`, missing fields, the slug
  pattern, the dead-letter retry limit, the security scheme names, and `401`, `422` and `429`. Generated clients accept normal answers now.
- **Removed:** `docker/docker-compose.yml`, which could no longer start and published databases with fixed passwords; the files only it used; `scripts/partition_maintenance.sh`, which maintained a table the server
  does not use; and settings that nothing reads (`GITHUB_WEBHOOK_SECRET`, `STRIPE_WEBHOOK_SECRET`, `JSON_LOGS`, the `OTEL_*` variables).

---

## [0.1.133] - 2026-12-24

Fixes in the life of a job: leases, results, retries, expiry and limits, over REST and gRPC. One migration replaces a trigger function and touches no table.

### Fixed

- **A worker that lost its lease is always told so.** `complete`, `fail` and `heartbeat` answered `409 LEASE_EXPIRED` only until the lease sweep ran (at most 10 seconds after the lease ended). As soon as the
  job was back in the queue, claimed by another worker or dead-lettered, the answer was `404`, on which the Node, Python and Go workers do not stop the handler: it ran on beside the new one. They now answer
  `409 LEASE_EXPIRED` whenever the `lease_id` is not the job's current one, and gRPC `FAILED_PRECONDITION` (`LEASE_EXPIRED` in `ProcessJobs`). A job that does not exist stays a `404`.
- **Repeating a `complete` or `fail` that was applied succeeds.** A worker whose answer got lost sends the call again with the same `lease_id`. It got a `409` ("Job is already completed") or, for a `fail`, a `404`, which most clients
  report as an error. It is a `200` now (gRPC success), and nothing happens twice. A failed job keeps the `lease_id` it was failed under until the next claim, as a completed one does.
- **A gRPC lease renewal without a length keeps the granted one.** `RenewLease` with `extension_secs` 0, which is what a client sends when it leaves the field out, renewed for 300 seconds and so cut a longer lease
  short. The job now keeps the length of its lease, as over REST. A claim without a length still gets 300 seconds.
- **A gRPC lease renewal counts as a sign of life of its worker**, as a REST heartbeat does. A worker busy in one long job was marked offline when it sent nothing else.
- **A NUL character no longer stops a job from being completed or failed.** Postgres cannot store `\u0000`, so a result or an error text that held one (text from a PDF, the output of a program, the name of an anonymous
  PHP class) was answered with a 500 every time, over REST and gRPC, and the finished job ran again until its retries were used up. The character is now removed from results and errors.
- **A NUL character in any other request is invalid input.** It is a `400 VALIDATION_ERROR` (gRPC `INVALID_ARGUMENT`) instead of a 500 (`INTERNAL`) that asks for a repeat: idempotency keys, worker ids, workflow steps, schedules,
  worker, queue, organization and webhook settings, and the payload, tags and key of a gRPC `Enqueue`. In `POST /jobs/bulk` only the item with the bad key fails; it used to take the whole batch down.
- **`expires_at` no longer deletes jobs that already ran.** Five minutes after the time had passed the sweep also removed dead-lettered jobs, against the plan's retention, and jobs waiting for a retry, with their history and
  without an event or completion webhook. It now removes only jobs that never started. A job that expires while it waits for a retry moves to the dead-letter queue and is announced like any other failure.
- **Retrying an expired job makes it runnable.** The retry of a single job, the dead-letter queue retry and the workflow retry answered `200`, but no worker could claim the job and the sweep deleted it. An `expires_at` that has
  passed is now cleared, also for the dependents that come back with the job; one that is still ahead is kept.
- **Steps of one workflow that finish at the same time no longer get a 500.** Two completions that shared several dependents, or a completion and a cancel of the workflow, locked the same rows in opposite orders. Postgres stopped
  one of them, the worker got an error for finished work, and the step ran again after its lease. The rows are now locked in one order (migration `20261224120000_dependents_lock_order` replaces `update_dependent_jobs`), and a
  completion or failure that still meets a deadlock is repeated by the server, over REST and gRPC.
- **A job that is retried while the dependency sweep runs keeps its dependents.** The sweep could cancel them just after the retry had looked for cancelled ones to bring back, and they stayed cancelled for good.
- **The events of a completed or failed job no longer depend on a second read.** When that read failed, `job.completed` named the queue `unknown` and the job's completion webhook was never sent.
- **A failed inbound webhook delivery leaves no job behind.** The job was stored before the delivery log, so an error in between was answered with a 500 for a job that existed, and the repeated delivery made a second one.
- **A repeated inbound webhook delivery is answered at a full plan limit.** With an `idempotency_key` whose job exists it got a `429`, although it creates nothing; now it is the `200` with that job, as on `POST /jobs`.
- **Leases follow the database clock.** `POST /jobs/claim` stamped a lease with the application's clock, read before it waited for a database connection, while every later check uses the database's. On a host whose clock was behind,
  or under load, a short lease was over when it was granted and the job ran twice; on one that was ahead, scheduled jobs were claimed early. The backoff of a failed job follows the database clock too.
- **`started_at` is the start of the current attempt over gRPC too.** gRPC claims kept the first attempt's, so the processing time of a retried job included the waiting (`avg_processing_time_ms`, `spooled_job_duration_seconds`).
- **A dead-letter queue retry wakes the workers and tells the dashboard.** `POST /jobs/dlq/retry` now publishes the queue wake-up and the `job.status_changed` event and moves the pending gauge, as the retry of a single job does.
- **`POST /jobs/bulk` announces the real status.** The `job.created` webhook of an item with a future `scheduled_at` said `pending`; it says `scheduled` now, as for `POST /jobs`.
- **`PUT /jobs/{id}/priority` no longer reports a change that came too late.** A job claimed in the same moment was answered with a 200; it is the `404` for a job that is no longer waiting.
- **The active-jobs limit holds for retries, by one rule.** The retry of a single job and of a workflow did not check it, so a Free organization could have any number of active jobs. They answer `429 QUOTA_EXCEEDED` (resource
  `active_jobs`) when the job and the steps it brings back do not fit, and change nothing. `POST /jobs/dlq/retry` now retries what fits, oldest first, and lists the rest in `skipped_jobs`; it refused the whole request before. It
  answers `429` only when nothing fits. No job leaves the dead-letter queue without a place in the queue.
- **Parallel requests no longer overshoot the active-jobs limit.** `POST /jobs`, `POST /jobs/bulk`, workflows, inbound webhooks, schedule triggers and gRPC `Enqueue` count again under a lock, in the transaction that stores the job.
- **A paused schedule can no longer open a queue over the plan's limit.** Resuming it, setting it active or triggering it checks the queue limit, as creating it does.

### Added

- **Retries and cancellations are in `GET /jobs/{id}/history`.** New events `retried` (job, dead-letter queue and workflow retry) and `cancelled` (a request, a cancelled workflow, or a job it waited for that cannot complete).

---

## [0.1.132] - 2026-12-24

A fix for a way to stall the server, and library updates. No migration.

### Security

- **One WebSocket message could stall the whole server.** A `Subscribe` command had no size limit, and each queue name in it was compared with all names before it, on a thread that also serves other
  requests: some hundred thousand names stopped the API for everybody while they were added. A message may now have 64 KiB (a larger one ends the connection) and a connection holds at most 1000
  subscriptions; a command over that adds nothing and gets an `Error` event.
- **Updated libraries with published security advisories.** `lettre` 0.11.23 to 0.11.26, the library that sends mail when `EMAIL_PROVIDER=smtp` (SMTP command and header injection, messages for a quoted
  address sent to another one, forged replies before STARTTLS, crashes and unbounded memory on hostile server replies); `serde_json` 1.0.151 to 1.0.157 (untrusted input could overflow the stack);
  `url` 2.5.8 to 2.5.9 (the same for nested `blob:` addresses); `jsonwebtoken` 11 to 12, which brings `curve25519-dalek` 5.1.0. An empty `JWT_SECRET` stops the server at start; it used to be accepted outside production.

---

## [0.1.131] - 2026-11-16

Fixes from a pre-release hunt of the job engine, the scheduler, limits and configuration, and a new setting, `DEFAULT_PLAN_TIER`. Five migrations (`20261116120000_workflow_progress_row_lock` and `20261116120100_deleted_dependency_closes_cancelled_dependents` replace the workflow progress and job-delete trigger functions; `20261116120200_worker_cap_ignores_silent_workers` replaces `worker_counts_toward_cap`; `20261116120300_expired_api_keys_leave_the_cap` replaces `get_org_resource_counts`; `20261116120400_dependent_jobs_trigger_scope` replaces `update_dependent_jobs`), no new route. Clients may notice: `POST /workflows/{id}/retry` answers `409` when every failed step was deleted (it returned `200` and a `running` workflow with nothing to run); `DELETE /queues/{name}` without `delete_jobs` answers `409` while the queue has `scheduled` jobs; `POST /webhooks/{org_id}/custom` to a queue name the organization does not have answers `429 QUOTA_EXCEEDED` over `max_queues`; a `completion_webhook` hostname is no longer resolved when the job is created (an address it resolves to is still refused at delivery), and outgoing webhook create, update and test give up resolving after 3 seconds; with `RUST_ENV` unset, unknown or `staging`, `http://` and loopback webhook URLs are refused; an idempotent replay no longer changes the existing job's `updated_at`; gRPC-run jobs have `GET /jobs/{id}/history` entries; workers silent for two minutes and expired API keys no longer count toward the plan caps. Operators: an unknown `REGISTRATION_MODE` or `DEFAULT_PLAN_TIER`, or a `HOST` that is not an IP address or `localhost`, now stops startup; the API server no longer releases jobs on shutdown.

### Security

- **Webhook URL checks no longer resolve hostnames with blocking DNS during a request** (API-2). Validating a `completion_webhook` on `POST /jobs` and an outgoing webhook URL on create, update and test called the system resolver synchronously on the async runtime, so a tenant could stall the server's worker threads with a hostname whose name server answers slowly. The synchronous check now only looks at the URL itself (scheme, blocked names and suffixes, IP literals); outgoing webhook create, update and test resolve the name asynchronously with a 3-second limit and still refuse a name that does not resolve or resolves to a blocked address; every delivery checks the address it connects to, as before. Test: `r0131_hunt_tests::api2_url_validation_does_not_block_on_dns`.
- **The webhook URL policy follows the server's environment** (API-4). It enforced HTTPS and blocked loopback targets only for exactly `RUST_ENV=production`, while the server treats an unset or unrecognized `RUST_ENV` as production (fail-safe): with `RUST_ENV` unset or `staging`, `http://127.0.0.1/...` completion and outgoing webhooks were accepted. The policy now comes from `settings.server.environment` (anything but development is strict), with the same `RUST_ENV` parse before the settings are loaded. Staging installs now need HTTPS webhook URLs. Test: `r0131_hunt_tests::api4_url_policy_follows_the_server_environment`.

### Added

- **`DEFAULT_PLAN_TIER` sets the plan of new organizations** (owner decision). Every organization was created on `free`, the hosted Free plan, so a self-hosted install was held to one worker, two queues and no workflows until an operator changed each organization. `DEFAULT_PLAN_TIER` (`free`, `starter`, `pro` or `enterprise`; trimmed, case-insensitive; default `free`, so spooled.cloud is unchanged) is the plan of organizations from `POST /organizations`, from email signup (`POST /auth/signup/complete`), and from `POST /admin/organizations` when the request names no `plan_tier` (an explicit `plan_tier` still wins). An unknown value stops startup with a message naming the setting. Tests: `r0131_hunt_tests::default_plan_tier_applies_to_public_create_and_signup`, `r0131_hunt_tests::default_plan_tier_unset_keeps_new_orgs_on_free`, `r0131_hunt_tests::default_plan_tier_parsing`.

### Fixed

- **A worker stopped without deregistering no longer blocks its own restart on the Free plan** (NP-1, reproduced on production). The worker cap counted every `healthy` or `degraded` worker until the stale-worker sweep marked it offline, and that sweep runs every five minutes on top of a two-minute threshold: after Ctrl+C, starting the worker again with Free's single slot failed with "workers limit reached (1/1)" for up to seven or eight minutes. Migration `20261116120200_worker_cap_ignores_silent_workers` counts a worker only while its last heartbeat is under two minutes old (the sweep's threshold), for every status; REST and gRPC registration use the same rule. Plan limits are unchanged. Test: `r0131_hunt_tests::np1_silent_worker_does_not_hold_the_free_worker_slot`.
- **Inbound custom webhooks respect the plan's queue cap** (API-1, reproduced live). `POST /webhooks/{org_id}/custom` to a queue name the organization did not have created the queue without the `max_queues` check `POST /jobs` makes, so a Free organization reached 5 queues of 2. A delivery to a new queue name now takes the same queues lock and check, in the transaction of the insert, and over the cap answers like `POST /jobs` (the limit error, nothing stored, the daily quota slot given back); deliveries to existing queues are unchanged. Test: `r0131_hunt_tests::api1_custom_webhook_respects_the_queue_cap`.
- **Idempotent replays and dependency completions no longer rewrite `updated_at` of finished jobs** (CORE-7). An enqueue that hit an existing idempotency key (`POST /jobs`, `POST /jobs/bulk`, gRPC `Enqueue`, inbound custom webhooks) answered with the existing job through `ON CONFLICT DO UPDATE`, and a completing dependency recomputed `dependencies_met` of every dependent; each wrote the row, so a job that had finished days ago got a fresh `updated_at`. Retention, the dashboard's `failed_24h` and `POST /jobs/dlq/purge` with `older_than` age finished jobs by it: such jobs were kept past retention, counted as recent failures and escaped a purge. Replays now insert with `ON CONFLICT DO NOTHING` and look the existing job up (the queue-scope rule of 0.1.128 is unchanged: a key that cannot see the job's queue still gets `409` / `FAILED_PRECONDITION`), and migration `20261116120400_dependent_jobs_trigger_scope` limits the trigger to pending and scheduled dependents. Tests: `r0131_hunt_tests::core7_idempotent_replays_leave_a_finished_job_untouched`, `r0131_hunt_tests::core7_dependency_completion_leaves_finished_dependents_untouched`.
- **Jobs run over gRPC have a history** (NP-5, reproduced). `GET /jobs/{id}/history` was empty for a job claimed, completed or failed over gRPC: only the REST paths wrote `job_history`. gRPC `Dequeue`, `StreamJobs`, `ProcessJobs`, `Complete` and `Fail` now write the events REST writes (`processing` with the worker and lease, `completed`, `retry_scheduled` or `deadlettered`), each with `source: "grpc"`, through the same insert (`queue::record_job_history`). Test: `r0131_hunt_tests::np5_grpc_claim_complete_and_fail_write_job_history`.
- **Expired API keys no longer count toward `max_api_keys`** (API-3, reproduced). The cap counted every active key, including keys whose `expires_at` had passed and that authenticate nothing, so an organization at its limit had to deactivate dead keys before it could create one. Migration `20261116120300_expired_api_keys_leave_the_cap` excludes them. Test: `r0131_hunt_tests::api3_expired_api_keys_do_not_count_toward_the_cap`.
- **`REGISTRATION_MODE` no longer falls back to `open` on a typo** (API-5). Any value other than `closed` or `invite` (including `close` or ` closed` with a space) meant open registration. The value is now trimmed and case-insensitive, and an unknown value stops startup with a message naming the setting. Test: `r0131_hunt_tests::api5_api6_config_parsing`.
- **Small database pools and `HOST=localhost` start** (API-6). `DATABASE_MAX_CONNECTIONS` of 4 or less failed validation unless `DATABASE_MIN_CONNECTIONS` was set too, because the minimum defaulted to 5; it now defaults to the smaller of 5 and the maximum (an explicit minimum above the maximum is still refused). `HOST=localhost` passed config and then failed to bind with "invalid IP address syntax"; it now binds 127.0.0.1, and a `HOST` that is not an IP address is refused at load with a message saying so. Test: `r0131_hunt_tests::api5_api6_config_parsing`.
- **Creating an API key no longer blocks a server thread on bcrypt** (API-7). `POST /organizations` (public in open registration), `POST /api-keys`, email signup and login, and admin organization create and key rotation hashed the new key at cost 12 directly on the async runtime, holding a worker thread for about 250 ms per call. They now hash on the blocking pool behind the same bounded gate as key verification. Test: `r0131_hunt_tests::api7_api8_key_hashing_off_the_runtime_and_masked_email_log`.
- **The email login rate-limit warning logs a masked address** (API-8). It logged the full email address; it now uses `mask_email` like every other email-login log line. Test: `r0131_hunt_tests::api7_api8_key_hashing_off_the_runtime_and_masked_email_log`.
- **Two workflow steps finishing at the same time no longer leave the workflow `running` for ever** (CORE-1, BEFLOW-03). The progress trigger counted the workflow's job statuses before it locked the workflow row, so when the last two steps completed in concurrent transactions each count still saw the other step `processing` and both wrote `running`: the workflow held a `max_workflows` slot, `workflow.completed` was never sent, and the scheduler sweep only closed workflows with a failed or cancelled step. Migration `20261116120000_workflow_progress_row_lock` locks the workflow row before counting, so the second transaction waits and counts the first one's result. The sweep now also closes a `pending` or `running` workflow whose steps are all finished and none failed or was cancelled, as `completed`, so workflows already stuck this way are repaired on the next pass. Tests: `r0131_hunt_tests::core1_concurrent_last_step_completions_finish_the_workflow`, `r0131_hunt_tests::core1_sweep_closes_a_running_workflow_whose_steps_all_completed`.
- **A workflow retry no longer runs a step whose dependency was deleted** (CORE-2). After a step dead-lettered, the sweep cancelled its dependents with a reason `POST /workflows/{id}/retry` re-opens. `POST /jobs/dlq/purge` (or `DELETE /queues/{name}?delete_jobs=true`, or `DELETE /jobs/{id}`) then deleted the step, its dependency edges went with it, and the retry re-opened the dependent with `dependencies_met = TRUE`: it ran although its dependency never succeeded, and the workflow could end `completed`. Migration `20261116120100_deleted_dependency_closes_cancelled_dependents` makes the delete trigger give such dependents the reason it already writes for pending ones ("Dependency job <id> was deleted before it completed"), which no retry re-opens; an `any` dependent that still has another dependency keeps its reason. A workflow retry that finds nothing left to re-open now answers `409` ("Workflow has no failed steps left to retry") and the workflow stays `failed` (it used to turn `running` with nothing to run). Test: `r0131_hunt_tests::core2_workflow_retry_after_dlq_purge_does_not_run_ungated_steps`.
- **`POST /jobs/{id}/dependencies` no longer loses a dependency that completes at the same moment** (CORE-3). The dependency's completion trigger could not see the uncommitted edge and the handler's recompute could not see the uncommitted completion, so the job stayed gated on a completed job and nothing re-checked it. The handler now locks the dependency rows (`FOR SHARE`, in id order) before it writes the edges: a completion in flight commits first and the recompute sees it, or a later one waits and its trigger sees the edge. Test: `r0131_hunt_tests::core3_dependency_added_while_it_completes_is_not_lost`.
- **Stopping the API server no longer puts external workers' jobs back to pending** (CORE-4). On every shutdown the server set every `processing` job of any worker registered with the same hostname back to `pending`, although the server runs no worker of its own: a worker on the same host (or in a container sharing its hostname) that was still running the job saw it claimed and run a second time. The release is gone; leases, the offline-worker sweep and deregistration return abandoned jobs, as before. Test: `r0131_hunt_tests::core4_api_shutdown_does_not_release_jobs`.
- **A cron fire that runs late inside the repeated fall-back hour no longer fires again the same day** (CORE-5). The next run was computed from the commit clock: `59 1 * * *` in New York fired 01:59 EDT, and a tick that committed at 01:01 EST stored the repeated 01:59 EST an hour later. It is now counted from the occurrence that fired, stepping forward until it is after the clock (after more than 128 missed fires it falls back to the clock, as the skip-missed policy did). Test: `r0131_hunt_tests::core5_late_fire_in_repeated_hour_does_not_fire_again_the_same_day`.
- **`DELETE /queues/{name}` refuses while a job waits for its retry** (CORE-6). The guard counted `pending` and `processing` jobs only; a retry waiting out its backoff has been `scheduled` since 0.1.126, so a paused queue whose jobs were all waiting retries lost its config row and with it the pause, and the retry ran. `scheduled` jobs now count (`409`, "... pending, scheduled or processing jobs"). Test: `r0131_hunt_tests::core6_queue_delete_refuses_while_a_retry_is_waiting`.
- **A database error in a cron schedule's limit check no longer loses the fire** (CORE-8). The scheduler treated it like a plan refusal: it recorded a failed run and advanced `next_run_at`. It now rolls back and leaves the schedule due, so the next tick fires the occurrence. Test: `r0131_hunt_tests::core8_cron_limit_check_db_error_retries_on_the_next_tick`.

### Documentation and self-hosting

- **Every getting-started path runs as written.** Testers followed the README and the guides verbatim on a clean machine; most paths failed. Fixed: a new `docker-compose.quickstart.yml` (published backend and dashboard images, Postgres, Redis, development mode, `DEFAULT_PLAN_TIER=enterprise`) is the README's first section; the production `.env` now includes the email settings the production build requires and generates secrets with `openssl rand -hex` (a base64 password with `/` broke `DATABASE_URL` about one time in three); the development `docker-compose.yml` uses an existing PgBouncer tag and the right ports, and `.env.example` points at them; `docker-compose.prod.yml` publishes the API and gRPC ports on `127.0.0.1` (configurable), makes the database host port configurable, stops with a clear message when `POSTGRES_PASSWORD` or `JWT_SECRET` is missing, and forwards `DEFAULT_PLAN_TIER` and the plan-limit JSON variables; the API key is read with `.api_key.key`; worker examples send `queue_name`, `worker_id` and `lease_id` and read `{"jobs": [...]}`; workflow examples use `key`; package names, sample responses, metric names and the plan table match the code; the gRPC quick start shows `-insecure`/`-cacert` for the TLS-enabled compose stack.
- **Kubernetes manifests deploy.** The PgBouncer image tag exists, the init container waits for the prefixed service name, the deployment receives the email, plan-tier and registration settings, and the README secret includes `redis-url`.
- `SECURITY.md` keeps the guidance about the old development gRPC key pair and drops the internal remediation notes.

---

## [0.1.130] - 2026-11-16

No route tells a caller without the admin key, or without the emailed code, whether an address has an account. No migration, no new route. Clients may notice: `GET /auth/check-email` without `X-Admin-Key` always answers `available: true, exists: false`; `PUT /organizations/{id}` with a billing email, `POST /organizations/billing-email/verification` and `POST /organizations` without the admin key no longer answer `409` for an address another organization has confirmed (the `409` comes from `POST /organizations/billing-email/verify`, after the code).

### Security

- **`GET /auth/check-email` no longer reveals which addresses have an account** (ENUM-01, external report). The route answered `exists` and `available` for any address to anyone, so registered emails could be listed by trying addresses (only a per-IP limit of 10 a minute and 60 an hour stood in the way). Without a valid `X-Admin-Key` it now answers `available: true, exists: false` for every well-formed address and reads no row, so neither the body nor the response time depends on the address; `signup_enabled` is unchanged. With the admin key the answer is the real one, as before. The fields stay, so the SDKs keep parsing the response. A user learns whether the address has an account from `POST /auth/email/verify` (`type: login` or `signup`), after the emailed code. Test: `r0130_email_enumeration_tests::enum01_check_email_tells_only_the_admin_whether_an_address_is_registered`.
- **API key holders can no longer test addresses through the billing email** (ENUM-02). `PUT /organizations/{id}` with a `billing_email` and `POST /organizations/billing-email/verification` answered `409` ("Another account already uses this billing email") before any code was sent, so anyone with a free account could check addresses one by one. Both now answer as for a fresh address: the address is stored unconfirmed (or as the pending change) and the code is sent. `POST /organizations/billing-email/verify` still refuses an address another organization has confirmed (`409`, now worded "Another account already uses this billing email"), after the code, which only the mailbox owner has. Test: `r0130_email_enumeration_tests::enum02_billing_email_routes_do_not_reveal_a_registered_address`.
- **`POST /organizations` answers `409` for a registered billing email only to the admin** (ENUM-03). In open registration (self-hosted) anyone could call it and read the `409`. Without a valid `X-Admin-Key` the address is now stored unconfirmed, which never resolves an email login; with the key (closed registration requires it) the `409` stays. Test: `r0130_email_enumeration_tests::enum03_public_org_create_tells_only_the_admin_about_a_registered_address`.

### Dependencies

- Lockfile updates for advisories published since 0.1.129: `rustls-webpki` 0.103.17 (RUSTSEC-2026-0382), `webpki-roots` 1.0.12 (RUSTSEC-2026-0381), `openssl` 0.10.82 (RUSTSEC-2026-0477, through `lettre`'s native-tls), `ctutils` 0.4.8 (RUSTSEC-2026-0385), `quinn-udp` 0.5.16 (RUSTSEC-2026-0538), `pulldown-cmark` 0.13.6 (RUSTSEC-2026-0414, -0433; build-time only). CI's `cargo audit` also ignores RUSTSEC-2026-0387 (`crypto-bigint` 0.5 under jsonwebtoken's ECDSA code; only HS256 is used) and RUSTSEC-2026-0459 (`libsqlite3-sys`, a lockfile entry: the sqlite driver is not built).

### Documentation

- `docs/openapi.yaml`: `check-email` describes the admin-only answer and the optional `X-Admin-Key` header; the `409` on billing-email verification start is gone and organization create's `409` says when it applies.

---

## [0.1.129] - 2026-10-16

`GET /workflows/{id}` returns each job's step key. One migration (`20261016130000_workflow_job_key` adds the nullable column `jobs.workflow_job_key`), no new route. Responses gain one field.

### Fixed

- **Workflow jobs read back with the key they were created with** (R0129-1). `POST /workflows` used each job's `key` only to wire dependencies and returned the key-to-id map once, in `job_ids`; nothing stored the key, so the jobs in `GET /workflows/{id}` had no `key` and a client that lost the create response could not tell its steps apart (the PHP SDK's `WorkflowJob::$key` was always `''`, and the Go and Node SDKs documented the gap). Workflow create now stores the key on the job (`jobs.workflow_job_key`) and the detail response sends it as `jobs[].key`. Workflows created before 0.1.129 did not record a key and return `key: null`. Test: `r0128_flow_tests::workflow_detail_returns_each_job_key`.

### Documentation

- `docs/openapi.yaml`: `POST /workflows` and `GET /workflows/{id}` describe `jobs[].key`.

---

## [0.1.128] - 2026-10-16

Thirty-two fixes from a second pre-release review of outgoing and inbound webhooks, organizations and tenancy, the job and workflow flow, the scheduler and gRPC, from a live probe of the API, and from the backend side of the dashboard and website reports. Two migrations (`20261016040000_webhook_delivery_retry_claim` adds `retry_claim_token` and `retry_claimed_at` to `outgoing_webhook_deliveries`; `20261016120000_any_mode_delete_dependents` replaces the function `cancel_blocked_dependents_of_deleted_job`), no new route. Clients may notice these response and behavior changes: webhook deliveries (organization webhooks, the test call and per-job completion callbacks) no longer follow redirects, so a 3xx is a failed attempt; `GET /api-keys` takes `limit` and `offset` and sends `X-Has-More`; an idempotency replay outside a queue-scoped key's scope is `409` on REST (`FAILED_PRECONDITION` on gRPC) instead of returning the other queue's job; `POST /billing/checkout` is `409` while an operator-set paid plan has no Stripe subscription; `POST /jobs/{id}/retry` on a job of a cancelled workflow is `409` and DLQ retry skips those jobs; workflow create rejects an out-of-range `priority`, `max_retries` or `timeout_seconds` and a past `expires_at` with `400` (job keys are still not validated); REST worker registration and gRPC `RegisterWorker` reject queue names that start with `.` or `-`; inbound custom webhooks accept the queue names `POST /jobs` accepts (`default`, names containing `..`) and answer `400` for U+0000; `GET /dashboard` has `jobs.scheduled`, its worker totals count every worker and its queues include configured queues that have no jobs; `GET /workflows/{id}` has a separate `progress.cancelled` count; and a manual delivery retry that loses to the pending automatic retry is `409`, a schedule update over the plan's payload cap is `403`, and gRPC `ProcessJobs` answers an illegal queue name with `INVALID_ARGUMENT` instead of `NO_JOBS`.

### Security

- **Webhook deliveries no longer follow redirects, so a 3xx is a failed attempt** (R0128-HOOK-01). The shared outbound client followed up to five redirects whose target passed the URL check. A redirected POST (301, 302, 303) is sent again as a GET with no body, so an endpoint that answered `302` to its slash-terminated address and `200` to the GET was stored as `success`, never retried, and the event never arrived; a 307 or 308 sent the signed body and the `X-Spooled-*` headers to the `Location`, a host the owner never configured. Organization webhooks, `POST /outgoing-webhooks/{id}/test` and per-job completion callbacks now use a client with no redirect policy: the 3xx is the response, the delivery log keeps its status code and `HTTP 302` as the error, and the attempt fails and retries like any other non-2xx. Tests: `http_client::tests::outbound_client_does_not_follow_redirects_to_allowed_hosts`, `http_client::tests::outbound_client_does_not_follow_redirects_to_blocked_hosts`.
- **Restoring a soft-deleted organization no longer brings back a verified billing email that a live organization now holds** (R0128-ORG-01). Soft delete leaves the verified address on the tombstone and the duplicate check ignores deleted rows, so after the owner signed up again an operator `PATCH /admin/organizations/{id}` with only a new `plan_tier` made two live organizations verified for one address; email login then took the older row and minted a new system key (`queues: ["*"]`) for the old organization's data. A restore that does not send a billing email now checks the stored address with `billing_email_taken`, and when a live organization holds it clears the billing email, its verification and any pending change. An address nobody else holds is kept. Test: `r0128_org_tests::org01_restore_drops_a_verified_email_held_by_a_live_org`.
- **An idempotency replay outside a queue-scoped key's scope no longer returns the other queue's job** (R0128-FLOW-06, R0128-RT-01). The key is unique per organization, and `POST /jobs`, `POST /jobs/bulk` and gRPC `Enqueue` answered a hit with that job's id and `created: false` after checking scope only on the queue in the request: a key limited to `emails` was handed the id of a `billing` job (`GET` of it is `404`), nothing was enqueued, and the bulk insert also touched the other job's `updated_at`. The lookup now reads the stored queue; when the key cannot see it, `POST /jobs` and `POST /jobs/bulk` answer `409 CONFLICT` ("Idempotency key is already in use", no job id, and a bulk request creates nothing) and gRPC answers `FAILED_PRECONDITION` with the same text. The insert conflict arm is guarded by `queue_in_key_scope`, so a race cannot update or return that row either. A replay the key can see is unchanged (`200`, `created: false`). Tests: `r0128_jobs_tests::flow06_rest_idempotency_replay_outside_queue_scope_is_409`, `r0128_jobs_tests::rt01_grpc_idempotency_replay_outside_queue_scope_hides_the_job`.

### Fixed

- **A manual delivery retry no longer runs beside the pending automatic retry** (R0128-HOOK-02). After a failed attempt the automatic retry sleeps its backoff and then sends the same in-memory delivery; `POST /outgoing-webhooks/{id}/retry/{delivery_id}` (or a second click) during that sleep sent as well, and both wrote the delivery row: a delivery stored as `success` was sent again, and the second failure rewrote it as `failed` and started more attempts. Every retry (automatic from the second attempt, and manual) now claims the row first with an update that matches the attempts it saw (`retry_claim_token` is bumped, `retry_claimed_at` is set), sends only if it won, and writes its outcome only while its token is current. The loser of a manual retry answers `409 CONFLICT` ("A retry of this delivery is already in progress") and neither sends nor writes; a delivery that succeeded in the meantime still answers success. A claim older than two minutes can be taken again, and a failed row write clears the claim, so the automatic chain continues with its remaining attempts. The auto-disable threshold is unchanged. Tests: `r0128_hooks_tests::hook02_manual_retry_does_not_overlap_the_automatic_retry`, `r0128_followup_tests::failed_delivery_write_releases_the_claim_and_retries`.
- **An inbound custom webhook payload containing U+0000 is `400`, not `500`** (R0128-HOOK-03). `POST /webhooks/{org_id}/custom` checked only the 5 MB size, so the escape reached the `jsonb` insert, Postgres refused it and the sender got `500 DATABASE_ERROR` (and retried) while `POST /jobs` answered `400 payload_contains_nul`. `CustomWebhookRequest` now runs the same NUL check on string values and object keys, before any insert or quota reservation. Tests: `r0128_hooks_tests::hook03_nul_in_custom_webhook_payload_is_400`, `webhook::tests::custom_webhook_rejects_nul_in_payload`.
- **Inbound custom webhooks accept the queue names `POST /jobs` accepts** (R0128-HOOK-04). `CustomWebhookRequest.queue_name` had its own denylist (`default`, `admin`, `system`, `internal`, `root`, and any name containing `..`) on top of the character rules, so a worker could claim `default` and `POST /jobs` could fill it while the webhook answered `400 reserved_queue_name`. It now uses `validate_queue_name_chars` only (letters, digits, `-`, `_`, `.`, not starting with `.` or `-`). Tests: `r0128_hooks_tests::hook04_custom_webhook_queue_names_match_post_jobs`, `webhook::tests::custom_webhook_accepts_the_same_queue_names_as_post_jobs`.
- **The completion-webhook example is the body that is signed** (R0128-HOOK-05). The guide showed `{event, created_at, data}` with `data.completed_at` and no `id`; every sender wraps `{job_id, queue_name, status, result | error}` in `{id, event, created_at, data}` and signs those bytes, so a verifier rebuilt from the sample could never match. Documentation only; the signed body is unchanged. Test: `r0128_hooks_tests::hook05_completion_webhook_docs_match_the_signed_body`.
- **The first use of a new queue name is serialized against `max_queues`** (R0128-ORG-02). The cap was check-then-insert on the pool, so ten parallel jobs into ten new names all saw the same count and all committed, and later jobs into those names skipped the cap because the queue existed. `POST /jobs`, `POST /jobs/bulk` and gRPC `Enqueue` now insert in a transaction that takes the per-organization `queues` lock when the queue is new, re-read whether the queue exists, and re-check the cap (`429 QUOTA_EXCEEDED` on REST, `RESOURCE_EXHAUSTED` on gRPC); a queue that already exists takes no lock. Schedule create, workflow create and the cron tick take the same lock before they open a queue. Tests: `r0128_jobs_tests::org02_new_queue_names_respect_max_queues`, `r0128_followup_tests::schedule_create_shares_the_job_queue_lock`, `r0128_followup_tests::workflow_create_shares_the_job_queue_lock`.
- **Setting a plan on a soft-deleted Stripe customer is no longer rewritten to free** (R0128-ORG-03). Soft delete cancelled the subscription but left `stripe_subscription_id` set; a later `PATCH /admin/organizations/{id}` with only `plan_tier` kept the id, committed the plan, then reconciled the cancelled subscription and wrote `free` over it, again on every later patch. A successful cancel during delete now clears `stripe_subscription_id` (the status stays `canceled`), and the admin patch reconciles from Stripe only when the request itself sets a subscription id. Test: `r0128_org_tests::org03_canceled_subscription_does_not_own_the_plan`.
- **The organization, its first API key and the signup token commit together** (R0128-ORG-04). `POST /organizations` inserted the organization and then its `Initial Admin Key` as two statements, so a failed key insert left a slug-holding organization nobody could authenticate to; `POST /auth/signup/complete` also marked the one-time token used before either insert, so a slug taken in between burned the token and created nothing. Both now run in one transaction, and the signup token is consumed in it after the inserts: a failed insert leaves the token usable. Test: `r0128_org_tests::org04_org_and_first_key_and_signup_token_commit_together`.
- **`GET /api-keys` pages, so older live keys can be revoked** (R0128-ORG-05, also the API half of the dashboard report DASH-30). The list was the 100 newest rows with no cursor and revoked rows included, so once an organization had created 100 keys the original, still active, key was absent from the only list the dashboard reads. The route now takes `limit` (1-100, default 100, clamped) and `offset`, orders by `created_at DESC, id DESC` and sends `X-Has-More: true|false`; the body is still a bare array. Test: `r0128_org_tests::org05_api_key_list_is_paged_newest_first`.
- **gRPC `Enqueue` treats a whitespace-only `idempotency_key` as no key** (R0128-RT-02). Only `""` was NULL, so a key of spaces or a newline was stored and every later enqueue with the same blank key came back `created: false` with the first job while REST stored NULL. The key now goes through `normalize_idempotency_key`; a non-blank key is stored as sent. Test: `r0128_jobs_tests::rt02_grpc_whitespace_idempotency_key_is_not_stored`.
- **`POST /billing/checkout` refuses an organization on an operator-set paid plan with no Stripe subscription** (R0128-SITE-01, backend half). Such an organization (Starter, Pro or Enterprise set by support, `stripe_subscription_id` empty) could complete a Starter checkout, and the webhook then wrote that plan over, for example, Enterprise. The call is now `409 CONFLICT` ("This organization is on a paid plan set by an operator and has no Stripe subscription. Contact support to change plans.") before any Stripe request. Free organizations and organizations with a subscription are unchanged. Test: `r0128_billing_tests::site01_checkout_refuses_an_operator_set_paid_plan`.
- **A workflow whose jobs expire no longer stays `pending` and keeps a plan slot** (R0128-FLOW-01). Workflow create stored a past `expires_at` as given, the expiry sweep deleted the job, and the workflow row (never touched by a status update again) counted toward `max_workflows` until someone cancelled it. Workflow create now rejects an `expires_at` in the past (`400 VALIDATION_ERROR`, "expires_at must be in the future"), and when the expiry sweep deletes jobs of a `pending` or `running` workflow it finishes the workflow in the same transaction once no active job is left: `failed` if a step failed or was dead-lettered, `cancelled` if a step was cancelled or removed (or no job is left), `completed_at` set. Tests: `r0128_flow_tests::workflow_create_rejects_a_past_expires_at`, `r0128_flow_tests::expiry_of_the_only_job_cancels_the_workflow`, `r0128_followup_tests::expiry_finishes_a_workflow_with_no_active_job`.
- **A `dependency_mode: any` child is no longer cancelled or gated while another alternative can still complete** (R0128-FLOW-02). The parent-failure sweep (`parent_job_id`), the expiry sweep and the DLQ retry looked only at the one dependency: a child with a second alternative was cancelled when its `parent_job_id` parent failed or expired, and DLQ retry of that parent forced `dependencies_met` to `FALSE` on a child another dependency had already satisfied, so it was cancelled the next time the parent dead-lettered. Those paths now apply the test the `job_dependencies` sweep uses (another alternative that is not failed, dead-lettered or cancelled keeps the child), and DLQ retry recomputes `dependencies_met` with `check_job_dependencies_met` for `any` children. Tests: `r0128_flow_tests::any_mode_child_survives_a_failed_parent`, `r0128_flow_tests::dlq_retry_keeps_a_satisfied_any_child_runnable`.
- **`POST /workflows/{id}/retry` no longer reopens steps a user cancelled** (R0128-FLOW-03). It set every failed, dead-lettered and cancelled step back to pending with no `last_error` test, so a step cancelled with `DELETE /jobs/{id}` (`last_error` NULL) ran after an unrelated step failed, while `POST /jobs/{id}/retry` and DLQ retry reopen only dependents the scheduler cancelled. Workflow retry now reopens failed and dead-lettered steps and cancelled steps whose `last_error` is one of the dependency-cancel reasons; a user cancel and a delete-trigger cancel stay cancelled. Test: `r0128_flow_tests::workflow_retry_reopens_dependency_cancels_only`.
- **A dead-lettered step of a cancelled workflow is not retried** (R0128-FLOW-04). Cancelling a workflow cancels only pending and scheduled steps, so a step that had dead-lettered stayed in the DLQ, and `POST /jobs/{id}/retry` or `POST /jobs/dlq/retry` (the DLQ filter kept `cancelled` workflows) put it back to pending, a worker ran its payload, and the workflow still read `cancelled`. `POST /jobs/{id}/retry` on such a job is now `409 CONFLICT` ("Job belongs to a cancelled workflow and cannot be retried"); DLQ retry by ids, by queue or for everything skips those jobs, leaves them in the DLQ and does not count them. Test: `r0128_flow_tests::cancelled_workflow_deadletter_is_not_retried`.
- **Workflow detail counts cancelled steps apart from failed ones** (R0128-FLOW-07, R0128-DASH-31 backend half). `GET /workflows/{id}` added `cancelled` jobs to `progress.failed`, while `GET /workflows` returns `failed_jobs`, which counts only failed and dead-lettered steps, so one workflow showed two failed counts and a cancelled workflow of ten steps read "failed: 10". `progress.failed` is now failed plus dead-lettered, and the new `progress.cancelled` counts cancelled steps (clients that do not read it keep working). Test: `r0128_flow_tests::workflow_detail_counts_cancelled_apart_from_failed`.
- **`PUT /schedules/{id}` applies the plan's payload cap** (R0128-SCHED-01). Create, manual trigger and every cron tick refuse a `payload_template` over the plan's cap (Free 64 KB, Starter 256 KB), but update checked only the 1 MB field limit, so a larger template was stored and each later fire recorded a failed run, enqueued nothing and still advanced `next_run_at`. Update now answers `403` (the text create gives) before writing, and the stored template and next fire are left alone; a name-only update does not re-check a template already stored. Test: `r0128_sched_tests::schedule_update_rejects_a_payload_over_the_plan`.
- **A cron fire stores a next run taken after its insert** (R0128-SCHED-02). The next run was computed once from the clock at the start of the batch and written without a future check, so a pass that outlasted the slot (a seconds-level cron, a slow insert) stored a `next_run_at` that was already due, and the next pass enqueued the same occurrence again. After a successful insert the next run is now computed from the database clock (`clock_timestamp()`) at commit, and the "queue is not claimable" path computes it when it writes. Other failure paths still advance from the batch clock. Test: `r0128_sched_tests::cron_success_stores_a_next_run_after_a_slow_insert`.
- **Deleting one branch of an any-join no longer cancels a child that can still run** (R0128-SCHED-03). The delete trigger `cancel_blocked_dependents_of_deleted_job` cancelled every pending or scheduled dependent whose `dependencies_met` was not true, with no `dependency_mode` test, so expiry, a queue purge or `DELETE` of one alternative cancelled a child whose other branch was alive, and its `last_error` is not a reason a retry reopens. Migration `20261016120000_any_mode_delete_dependents` makes an `any` child cancelled only when no other dependency can still complete (the edge to a surviving dependency stays); an `all` child is cancelled as before. The trigger locks the dependents first (found through the `parent_job_id` and `job_dependencies` indexes, `FOR NO KEY UPDATE` in id order), so two overlapping deletes of the last two alternatives cannot both decide the other is alive and leave a child the orphan sweep would release. Tests: `r0128_sched_tests::deleting_one_any_mode_alternative_leaves_the_child`, `r0128_followup_tests::overlapping_any_mode_deletes_cancel_the_child`.
- **Dependents cancelled by the expiry sweep get `job.cancelled`** (R0128-SCHED-04). The sweep announced only `parent_job_id` children; workflow dependents (`job_dependencies`) were cancelled inside the delete trigger, which writes no webhook, and the later dependency sweep only sees pending rows. The sweep now cancels the `job_dependencies` children of the expiring jobs itself, with the same any/all test, before the delete, with `last_error` "Dependency job `<id>` expired before it completed", and dispatches `job.cancelled` with reason `dependency_expired` (`parent_expired` for `parent_job_id` children as before). Test: `r0128_sched_tests::expiry_cancels_a_blocked_dependency_child`.
- **Workflow create answers `400` for an out-of-range `priority`, `max_retries` or `timeout_seconds`** (R0128-LIVE3-01, R0128-LIVE3-04). A `priority` outside -100..100 reached the `jobs_priority_check` constraint and came back as `500 DATABASE_ERROR`, and `max_retries` and `timeout_seconds` outside 0..100 and 1..86400 were silently clamped (`500` stored as `100`, `0` as `1`). `CreateWorkflowRequest.jobs` now checks all three per job ("Priority must be between -100 and 100", "Max retries must be between 0 and 100", "Timeout must be between 1 and 86400 seconds") without turning on the job key and payload rules that never ran here. Tests: `r0128_live3_tests::workflow_job_priority_out_of_range_is_validation_error`, `r0128_live3_tests::workflow_job_retries_and_timeout_out_of_range_are_validation_errors`, `workflow::tests::test_workflow_job_queue_name_matches_claim_rules`.
- **gRPC `ProcessJobs` rejects an illegal queue name like `Dequeue`** (R0128-LIVE3-02). A `Dequeue` message inside the stream skipped the shared validator, so a name of 101 characters, with a space or starting with `-` came back as `NO_JOBS`, which a worker treats as an empty queue and polls again. The stream answers an error response with code `INVALID_ARGUMENT` and the validator's text. Test: `r0128_live3_tests::process_jobs_dequeue_rejects_an_illegal_queue_name`.
- **Worker registration rejects queue names that start with `.` or `-`** (R0128-LIVE3-03). REST `POST /workers/register` checked only the characters and gRPC `RegisterWorker` only length and characters, so a worker could register for a queue that `POST /jobs` and claim refuse (`-queue`, `.queue`) and would never be given a job. Both now apply the claimable-name rule (`400 VALIDATION_ERROR` on REST, `INVALID_ARGUMENT` "Queue name cannot start with dots or dashes" on gRPC). Tests: `r0128_live3_tests::rest_worker_register_rejects_a_queue_name_claim_will_not`, `r0128_followup_tests::grpc_register_rejects_a_queue_name_starting_with_dot_or_dash`, `worker::tests::test_register_queue_name_matches_claim_rules`, `worker_service::tests::test_validate_queue_name`.
- **`CreateWorkflowRequest.jobs` is documented as at most 100 items** (R0128-LIVE3-05). `docs/openapi.yaml` said `maxItems: 1000`, the server has capped at 100 ("Workflow must have 1-100 jobs") since the DoS reduction, so generated clients allowed a request the API refused. Documentation only. Test: `r0128_live3_tests::openapi_workflow_jobs_are_capped_at_100`.
- **`GET /dashboard` reports `jobs.scheduled`** (R0128-DASH-29, backend half). The overview counted only `pending`, `processing` and the 24-hour outcomes, so five thousand retries waiting out their backoff (`scheduled` since 0.1.126) read as a pending count of 0 and an "all systems normal" home page. `jobs.scheduled` is a separate count; `pending` is unchanged. Test: `r0128_dash_tests::dashboard_job_counts_keep_scheduled_apart_from_pending`.
- **`GET /dashboard` worker totals count every worker** (R0128-DASH-32, backend half). The totals kept only workers with a heartbeat under one minute, while the reaper marks a worker `offline` after two, so a silent worker left both the healthy count and the total and the home page read `4 / 4`. `workers.total` is now every worker of the organization (with the same queue-scope rule), `healthy` is status `healthy` with a heartbeat in the last two minutes, and `unhealthy` is the difference. Test: `r0128_dash_tests::dashboard_worker_totals_include_recent_and_offline`.
- **`GET /dashboard` queues include configured queues that have no jobs** (R0128-DASH-35, backend half). The queue list was aggregated from `jobs` and capped at 20 names, so a queue paused before its first job, or whose jobs retention had removed, was missing from the panel and from the paused tally. It is now built from `queue_config` plus the implicit queues that have jobs, paused queues first, then by name, still capped at 20. Test: `r0128_dash_tests::dashboard_queues_include_config_rows_with_no_jobs`.

### Documentation

- `docs/openapi.yaml` and the guides: outgoing webhooks never follow redirects and a manual retry can answer `409`; the completion-webhook body; inbound custom webhook queue names and the NUL `400`; `GET /api-keys` `limit`, `offset` and `X-Has-More`; the idempotency `409` for a queue-scoped key; `POST /billing/checkout` `409` for an operator-set plan; the `409` on retrying a job of a cancelled workflow, DLQ retry skipping those jobs, and workflow retry reopening only dependency-cancelled steps; workflow create limits (`priority`, `max_retries`, `timeout_seconds`, `expires_at`, at most 100 jobs) and `progress.cancelled`; the claimable-name rule for worker registration and the `ProcessJobs` check; the schedule update payload cap; and the `GET /dashboard` fields.
- Knowledge base: `dataflows/jobs-queue.md`, `dataflows/webhooks.md`, `dataflows/grpc-rest.md`, `dataflows/billing-stripe.md`, `dataflows/auth.md`, `MAINTENANCE.md`, and findings R0128-HOOK-01..05, R0128-ORG-01..05, R0128-RT-01 and -02, R0128-FLOW-01..04, -06 and -07, R0128-SCHED-01..04, R0128-LIVE3-01..05, R0128-DASH-29, -31, -32 and -35 and R0128-SITE-01. R0128-FLOW-05 (a lease-expiry requeue stores `pending` with no backoff) was checked and closed: the lease has already run out before the job can be claimed again, so attempts are spaced by the lease, and the guide asks only for the same retry-or-dead-letter decision.

---

## [0.1.127] - 2026-10-15

The two P3 items left open in 0.1.126. No migration, no new route. One validation change: gRPC calls that take a queue name now accept 1-100 characters, not 255.

### Fixed

- **gRPC `Dequeue`, `StreamJobs`, `GetQueueStats` and the other queue-name calls accept 1-100 characters, like REST** (R0127-1). The shared gRPC validator allowed up to 255 while `Enqueue`, `RegisterWorker` and every REST route cap at 100, so a worker could poll a 101-255 character queue no job can be enqueued to. A longer name is now `INVALID_ARGUMENT` ("Queue name must be 1-100 characters"); production held no queue, job, worker or schedule with a longer name. Test: `r0126_grpc_parity_tests::grpc_queue_name_validator_counts_characters_not_bytes`.
- **Recomputing a child's dependency flag calls `check_job_dependencies_met` once, not twice** (R0127-2). The parent-completion updates (`complete_with_worker_and_org`, the org-less fallback, the gRPC/REST completion path) and the scheduler's dependency sweep called the function in `SET` and again in `WHERE`, two queries each time. Each now computes it once per child in a `FROM` subquery (the function is `VOLATILE`, so Postgres does not inline it) and keeps the status and parent conditions on the updated row. Behavior is unchanged. Tests: `r0126_jobs_realtime_tests::jobs02_parent_completion_does_not_clear_unmet_dependency` and the existing dependency and workflow suites.

---

## [0.1.126] - 2026-10-15

Thirty-two fixes from a pre-release review of billing, authentication, the job lifecycle, realtime and gRPC, and from a live probe of the API. Two migrations (`20261015120000_revoked_sessions` creates the table `revoked_sessions`; `20261015120100_workflow_progress_deadletter` replaces the function `update_workflow_progress`), no new route. Clients may notice these response and behavior changes: a retry that waits for a future run time now has status `scheduled` (it was `pending`); schedules, workflows and incoming-webhook configs reject queue names a worker cannot claim (`400`); `POST /auth/validate` reports `valid: false` for refresh tokens and for inactive or expired keys, and can answer `503`; a custom rate-limit override of `0` now blocks (`429`) instead of allowing one request per second; changing a verified billing email ends the old email-login sessions; gRPC `RegisterWorker` caps queue names at 100 characters, and a negative `max_retries` or an unknown heartbeat status is `INVALID_ARGUMENT`; and a worker deregister no longer requeues a job whose lease is still live.

### Security

- **Replacing the verified billing email now ends the old email login** (R0126-AUTH-01). Email login is a bearer for the organization id stored on the one-time code and for the long-lived system key (`is_system`, `queues: ["*"]`) that `POST /auth/email/verify` mints, and neither `POST /organizations/billing-email/verify` nor the admin `PATCH /admin/organizations/{id}` touched them: a code sent to the old address kept working for its 10 minutes, and a session minted before the change kept working for the whole refresh lifetime (24 days by default). A change of a verified address now runs in one transaction with `revoke_email_login_identity`: it marks the unused login codes of the old address used and deactivates the organization's email-login system key (its auth-cache entry is dropped after the commit); the next login creates a new key. `POST /auth/email/verify` also accepts an organization only while the code's address is still its verified billing email. Re-confirming the same address changes nothing. Test: `r0126_billing_auth_tests::auth01_billing_email_change_invalidates_old_login`.
- **Logout is durable: the session revocation lives in Postgres and Redis only caches it** (R0126-AUTH-02). Logout wrote `session_revoked:{sid}` only to Redis, and every check read a missing key, a Redis error or no Redis as "not revoked" while the refresh token stays valid for `expiration_hours x 24`: an `allkeys-lru` eviction or one timed-out `GET` revived a logged-out session, and `POST /auth/refresh` minted new access tokens. Migration `20261015120000_revoked_sessions` adds `revoked_sessions (sid, expires_at)`; `POST /auth/logout` writes the row first (a failed write is `503`; expired rows are pruned on each logout) and the Redis keys after it. `is_token_revoked` now takes the pool: for a token with a session id, a missing Redis key or a Redis error falls back to `revoked_sessions`, so an eviction no longer revives a session and a Redis outage no longer logs live sessions out. A token without a session id (issued before 0.1.114) has only the Redis blacklist and still fails closed. A Postgres error during the check is a `503` on `/auth/refresh`, `/auth/me`, `/auth/validate` and the API middleware, never a `401`; an open realtime stream keeps running and checks again at its next re-check. Sessions logged out before this release were recorded only in Redis and stay revoked as long as those keys live. Tests: `r0126_billing_auth_tests::auth02_logout_survives_redis_eviction`, `auth02_redis_outage_checks_revocation_in_postgres`.
- **`POST /auth/validate` and `GET /auth/me` accept only what the API middleware accepts** (R0126-AUTH-04). Both trusted the signature (`/auth/me` also `is_active`): `/auth/validate` answered `valid: true` for a refresh token, a token of a revoked key and a token of an expired key, and skipped the revocation check when Redis was absent or failing; `/auth/me` returned the organization's name, slug, plan and billing email for an expired key's unexpired access token. Both now call the middleware's `authenticate_jwt_token` (access token, revocation, key active and unexpired, organization not deleted). `/auth/validate` answers `200` with `valid: false` and an `error` for every `401` reason, and `503` or `500` (not `valid: false`, which would log the user out) when the check could not run; `/auth/me` answers the same `401`, `503` or `500`. `/auth/me` also reports the key's current `queues` instead of the list frozen in the token (R0126-AUTH-03: the dashboard offered Delete organization for a key narrowed after login); `/auth/refresh` still copies the token's list into the next token, which no route trusts because the middleware reloads the scope on every request. Test: `r0126_billing_auth_tests::auth04_validate_and_me_reject_tokens_middleware_rejects`.
- **A queue scope or rate limit changed while a key authenticates is no longer cached stale** (R0126-AUTH-05). The API-key cache stored the record read before the slow bcrypt verify and re-read only `is_active`, so a `PUT /api-keys/{id}` that committed during the verify (new `queues` or `rate_limit`) was served from the cache for `API_KEY_CACHE_TTL_SECS` (60 s): a key narrowed to `orders.*` could still enqueue and claim everywhere for that minute. The re-read before caching now selects `is_active, rate_limit, expires_at, queues` and caches that row. Test: `r0126_billing_auth_tests::auth05_api_key_cache_sees_queue_update_during_bcrypt`.

### Fixed

- **A late `customer.subscription.updated` no longer puts a cancelled subscription back, and an `incomplete` subscription no longer grants the paid tier** (R0126-BILL-01). `subscription.deleted` clears `stripe_subscription_id`, but a same-second `updated` with status `canceled` matched the now-NULL id and wrote it back; the website treats any id as a live subscription, so Upgrade turned into "Manage billing" and no checkout could start. An `incomplete` subscription (a delayed payment such as SEPA) was mapped to its price's plan before any money arrived. A terminal status (`canceled`, `unpaid`, `incomplete_expired`) now matches only the subscription the organization is on and writes a NULL id; `incomplete` keeps the current tier (`resolve_plan_tier` returns none); and `checkout.session.async_payment_failed` clears an `incomplete` subscription of that session (status `incomplete_expired`, id NULL, tier `free`, rate-limit cache dropped) instead of only logging. Test: `r0126_billing_auth_tests::bill01_canceled_subscription_update_does_not_restore_id_or_grant_unpaid_plan`.
- **Deleting an organization cancels the subscriptions a checkout replaced, too** (R0126-BILL-02). `cancel_subscription_before_org_delete` cancelled only `stripe_subscription_id`; the ids in `stripe_superseded_subscription_ids` (kept until Stripe confirms their cancel) went on billing, and the retry of the checkout webhook found no row and was acknowledged. Delete, by the owner and by an admin, now cancels every id of that list as well as the current one before it removes anything, and any Stripe failure aborts the delete with the existing `409`. Because delete has already cancelled the list, a checkout retry that finds no row is acknowledged on purpose. Test: `r0126_billing_auth_tests::bill02_org_delete_cancels_superseded_subscriptions`.
- **gRPC `Enqueue` reserves the daily quota before it inserts, and answers a replay at the cap with the existing job** (R0126-BILL-03). The limit check ran first, the job was inserted, and only then the daily counter was incremented; over the cap the row was deleted by a best-effort `DELETE`, so a worker could claim a job the client was told was refused, a failed delete left an uncounted job, and a retry of an `idempotency_key` at the cap got `RESOURCE_EXHAUSTED` instead of `created: false`. The idempotency key is now looked up first, the daily counter is reserved with `try_increment_daily_jobs` before the `INSERT`, and the reservation is refunded when the insert fails or the row already existed, as on REST. Test: `r0126_billing_auth_tests::bill03_grpc_replay_at_daily_cap_returns_existing_job`.
- **A request refused by a per-key rate limit no longer spends an organization token** (R0126-BILL-04). The organization bucket was charged before the key's per-minute window and a key `429` never gave the token back, so one runaway key drained the plan bucket and starved every other key. The key window is now checked first, on REST and on gRPC (`charge_rate_limits` in the queue and worker services); the organization bucket is charged only for a request the key allows. A tie in the `X-RateLimit-*` headers still reports the organization. Test: `r0126_billing_auth_tests::bill04_key_limit_does_not_spend_org_token`.
- **A custom rate-limit override of `0` blocks** (R0126-BILL-05). `custom_limits.rate_limit_requests_per_second` and `rate_limit_burst` accept `0`, but the REST middleware, the gRPC services and `check_token_bucket` clamped it with `.max(1)`, so an organization frozen this way still got one request per second. Zero is no longer clamped when the limits are read or cached, and `check_token_bucket` refuses before the script when either value is `0`: `429 RATE_LIMIT_EXCEEDED` with `Retry-After: 60` on REST, `RESOURCE_EXHAUSTED` on gRPC. Test: `r0126_billing_auth_tests::bill05_zero_rate_limit_override_rejects`.
- **`invoice.paid` and `invoice.payment_failed` touch only their own subscription and ignore stale events** (R0126-BILL-06). Both updated every organization with that `stripe_customer_id`, whatever subscription the invoice belonged to, and never read `stripe_last_event_at`, so a redelivered older `invoice.payment_failed` made an active subscription `past_due` (and a delayed `invoice.paid` made an unpaid one `active`). They now require `stripe_subscription_id` to equal the invoice's subscription, skip `plan_tier = 'deleted'`, and skip an invoice older than the last subscription event; they still do not advance that clock. Test: `r0126_billing_auth_tests::bill06_stale_invoice_event_does_not_overwrite_subscription_status`.
- **Deregistering a worker no longer requeues a job whose lease is still live** (R0126-JOBS-01). `POST /workers/{id}/deregister` and gRPC `Deregister` set every `processing` job of the worker back to `pending` and cleared the lease, although the handler was still running: another worker claimed the job, the first worker's `complete` no longer matched, and the payload ran twice. The new `queue::release_jobs_for_deregistered_worker` releases only jobs whose lease is expired or was never set and that still have retries left: they go back to `pending` with `retry_count + 1`, `last_error` "Worker deregistered" and a `retry_scheduled` history row. A live lease stays with the worker until the job completes or the lease expires and the recovery sweep takes it, the rule the offline-worker sweep already followed. Tests: `r0126_jobs_realtime_tests::jobs01_deregister_keeps_live_lease_and_requeues_expired`; `bughunt_regression_tests::w8_jobsapi::w8_worker_counters_count_reported_outcomes_only` now expects the job to stay `processing`.
- **Completing a `parent_job_id` parent no longer marks the child runnable while its other dependencies are unmet** (R0126-JOBS-02). `complete_by_worker`, `complete_with_worker_and_org` and the 10-second sweep `update_job_dependencies` set `dependencies_met = TRUE` from `parent_job_id` alone and overwrote the `FALSE` that `check_job_dependencies_met` had stored for a child that also waits on `job_dependencies` rows (`POST /jobs/{id}/dependencies`). Claim treats `TRUE` as ready, so the child ran before the other dependency, and the dependency-cancel sweep and parent delete skipped it afterwards. All three now store `check_job_dependencies_met(id)` and only where it differs; a still-blocked child becomes `FALSE`, not `NULL` (which claim reads as ready). Test: `r0126_jobs_realtime_tests::jobs02_parent_completion_does_not_clear_unmet_dependency`.
- **A dead-lettered or cancelled workflow step updates the workflow row at once** (R0126-JOBS-03). `update_workflow_progress` ran only when a job became `completed` or `failed`, but worker failures are stored as `deadletter` and dependency cancels as `cancelled`, so `GET /workflows` kept `status: running` and `failed_jobs: 0` until a later completed or failed step or the idle sweep. Migration `20261015120100_workflow_progress_deadletter` lets all four statuses in (its recount already counted `deadletter` and `cancelled`; a terminal workflow stays terminal). Existing rows are not recomputed; the idle sweep still closes a workflow with no active step. Test: `r0126_jobs_realtime_tests::jobs03_deadletter_and_cancelled_update_workflow_progress`.
- **Lease-expiry and offline-worker requeues write job history** (R0126-JOBS-04). The scheduler returned a job to `pending` with `retry_count + 1` and a new `last_error` without a `job_history` row (only the dead-letter half of the same sweeps wrote one), so the timeline of `GET /jobs/{id}/history` showed the claim and a later success but not the timeout. Both requeues now insert a `retry_scheduled` row (`error`, `retry_count`, `organization_id` in `details`) in the same statement. Test: `r0126_jobs_realtime_tests::jobs04_lease_and_offline_requeues_write_history`.
- **A retry waiting for its backoff is `scheduled`, not `pending`** (R0126-JOBS-05). A failed job with retries left was stored `pending` with `scheduled_at` in the future, while a job created with a future `scheduled_at` is `scheduled`; `GET /jobs?status=scheduled` and the `scheduled` count of `/jobs/stats` skipped the retry and the `pending` count included a job no worker could claim yet. REST fail (`fail_by_worker` and the legacy `fail`), gRPC `Fail` and `ProcessJobs` fail now store `scheduled`; claim already waits for `scheduled_at` and the scheduler's activation moves the job to `pending` when it is due. `will_retry`, `retry_delay_secs` and the response shapes are unchanged; `FailByWorkerOutcome.new_status` is `scheduled` for a retry. Tests: `r0126_jobs_realtime_tests::jobs05_retry_is_scheduled_until_it_is_due`; `bughunt_regression_tests::grpcq::grpc_dead_letter_keeps_retry_count_like_rest`, `w8_jobsapi::w8_worker_counters_count_reported_outcomes_only` and `integration_tests::test_fail_by_worker_reschedules_with_valid_lease` now expect `scheduled`.
- **The WebSocket accepts the SDK and quickstart subscribe messages** (R0126-RT-01, live repro R0126-LIVE2-01). `ClientCommand` was tagged on `cmd` with no aliases, so only `"Subscribe"`, `"Unsubscribe"` and `"Ping"` parsed; the Go, Python and PHP SDKs send lowercase `cmd`, the docs quickstart sends `{"type":"subscribe","queues":[...]}`, and every other frame was dropped without a word, leaving the socket on its (usually empty) query filter and delivering every event of the organization. `cmd` (or `type`) is now case-insensitive, `queue` and `queues: [...]` are both read, and `null`, a missing field and `""` all mean "not set" (PHP sends `null` for the field it is not using). A frame that is not a recognized command (message "Unrecognized realtime command"), or that names an invalid queue, gets an `Error` event and the socket stays open; `Ping` is answered with a `Ping` event; a queue outside the key's scope is still ignored silently. Tests: `r0126_jobs_realtime_tests::rt01_websocket_accepts_sdk_and_quickstart_subscribe`, `realtime::tests::test_client_command_deserialization`.
- **WebSocket subscriptions combine with OR, and an unsubscribe removes only what it names** (R0126-RT-02, live repro R0126-LIVE2-02). The socket kept one filter that ANDed `queue` and `job_id`, so subscribing to a queue and then to a job showed only that queue's events for that job, a later queue replaced the earlier one, and an `Unsubscribe` that omitted a field (`job_id: null`) cleared the other one. The socket now holds a list: one subscribe adds one filter per named queue (each ANDed with the command's `job_id`), an event is delivered when any filter matches (an empty list means everything the key's scope allows), and an unsubscribe removes the filters whose named fields all match; naming nothing removes nothing. The upgrade query `queue` / `job_id` is the first filter, and global SSE `GET /events` uses the same matching. Tests: `r0126_jobs_realtime_tests::rt02_subscriptions_are_or_and_unsubscribe_is_partial`, `realtime::tests::test_subscription_list_is_or_and_unsubscribe_keeps_other_filters`.
- **`GET /events` ends with an `error` event when its event channel is lost** (R0126-RT-03). A failed Redis subscribe, or a pub/sub connection that closed later, left the stream open with only `system.health` (and `redis: true` again once Redis was back) for the rest of its 30 minutes, with no sign to the client that job events had stopped. It now sends an `error` event and ends the stream, as the WebSocket does with close code `1011`; without Redis configured it stays health-only. Test: `r0126_jobs_realtime_tests::rt03_sse_ends_when_the_event_channel_closes`.
- **gRPC `RenewLease` and `ProcessJobs` renew stamp the lease with the database clock** (R0126-RT-04). `lease_expires_at` was `Utc::now() + extension` taken in Rust before the statement had a connection, while the statement's own guard and every later complete, fail and reclaim compare with Postgres `NOW()`: a wait for a pooled connection (up to `DATABASE_ACQUIRE_TIMEOUT_SECS`, 30 s) or a clock offset could store an expiry already in the past and still answer `success: true`. Both paths now set `NOW() + make_interval(secs => extension)` and return the stored value (`RETURNING`), as REST heartbeat does. Test: `r0126_jobs_realtime_tests::rt04_renew_lease_expiry_survives_pool_acquire_wait`.
- **Retrying a delivery of an auto-disabled outgoing webhook keeps the `auto_disabled` marker** (R0126-RT-05). `record_attempt` wrote `success` or `failed` over `last_status` on every attempt, but a manual retry only forces `enabled` on its in-memory copy: after a successful retry the row was `enabled = false`, `failure_count = 0`, `last_status = success`, so the dashboard dropped the re-enable banner and showed "Turned off manually" while `fan_out` (which needs `enabled = true`) still delivered nothing. `last_status` stays `auto_disabled` while the webhook is disabled; once a `PUT` re-enables it, the next delivery replaces the marker as before. Tests: `r0126_jobs_realtime_tests::rt05_retry_keeps_auto_disabled_status`, `rt05_reenabled_webhook_delivery_replaces_auto_disabled_status`.
- **Workflows, schedules and incoming webhooks accept only 1-100 character queue names** (R0126-LIVE-01). `POST /jobs`, `/jobs/claim` and worker registration allow 1-100 characters, but workflow jobs, schedules and `POST /webhooks/{org_id}/custom` allowed up to 255, so a job could be stored that claim rejects forever (workflow create, the schedule trigger and the webhook all succeeded, and the job stayed `pending`). `WorkflowJobDefinition.queue_name`, `CreateScheduleRequest.queue_name` and `CustomWebhookRequest.queue_name` are now 1-100 characters. Each workflow job's queue name is now checked against those rules (letters, digits, `-`, `_`, `.`, not starting with `.` or `-`); before, the validator only counted the jobs. The other per-job rules (job `key`, `priority`, `max_retries`, `timeout_seconds`) still do not run on create, so workflows that clients create today are not newly refused. A queue name of 65-100 characters stays valid. Tests: `r0126_jobs_realtime_tests::live01_queue_names_match_claim_rules`, `workflow::tests::test_workflow_job_queue_name_matches_claim_rules`.
- **Schedules reject queue names with characters claim refuses, and a stored bad one is never enqueued** (R0126-LIVE-02). `CreateScheduleRequest` checked only the length, so `"zzqa bad 1"` was stored; its triggered job could be neither claimed nor listed by queue. Create now applies the character rules of `POST /jobs` (letters, digits, `-`, `_`, `.`, not starting with `.` or `-`; `400 VALIDATION_ERROR`). For a schedule stored before that rule, `POST /schedules/{id}/trigger` answers `400` without enqueuing, and the cron tick writes a `failed` `schedule_runs` row ("queue name is not claimable...") and advances `next_run_at` instead of staying due on every tick (`models::is_claimable_queue_name`). Test: `r0126_jobs_realtime_tests::live02_trigger_and_cron_skip_unclaimable_queue`.
- **A blank incoming-webhook `idempotency_key` is no key** (R0126-LIVE-03). `POST /webhooks/{org_id}/custom` bound `""` or `"   "` as a real value, and the unique index made every later blank delivery of the organization return the first job (and its queue). It now goes through `normalize_idempotency_key`, as `POST /jobs` does, and a blank key is stored as NULL, so each delivery creates its own job. Test: `r0126_jobs_realtime_tests::live03_blank_webhook_idempotency_key_is_null`.
- **SSE `queue.stats` no longer counts `scheduled` jobs as `pending`** (R0126-LIVE2-03). `load_queue_stream_counts` folded `scheduled` into `pending`, while REST `pending_jobs` and gRPC `pending` count only `status = 'pending'`. `scheduled` is now left out of the event's counts (`add_queue_stream_count`). Tests: `r0126_grpc_parity_tests::live2_03_sse_queue_stats_does_not_count_scheduled_as_pending`, `realtime::tests::queue_stream_counts_do_not_treat_scheduled_as_pending`.
- **gRPC `RegisterWorker` caps queue names at 100 characters** (R0126-LIVE2-04). It allowed 255, so a worker could register for a queue that REST registration and gRPC `Enqueue` reject (`INVALID_ARGUMENT`, "Queue name must be 1-100 characters"). The worker validator counts characters, not bytes, and so does the shared `grpc::validation::validate_queue_name` (a 100-character name of 3-byte letters used to register and then fail on `Dequeue`; its cap stays 255 for the calls that use it). Tests: `r0126_grpc_parity_tests::live2_04_grpc_register_worker_rejects_queue_names_over_100`, `grpc_queue_name_validator_counts_characters_not_bytes`; `worker_service::tests::test_validate_queue_name`.
- **gRPC `Complete` without a `result` stores NULL, like REST** (R0126-LIVE2-05). It stored `{}` (`struct_to_json_opt(None)`), while REST `complete_by_worker` binds SQL NULL, so `GET /jobs/{id}` showed `result: {}` for one and `null` for the other. An omitted result is NULL on unary `Complete` and on `ProcessJobs`; an explicit empty `Struct` still stores `{}`. The `job.completed` webhook of such a job now carries `"result": null` (as for REST), not `{}`. Tests: `r0126_grpc_parity_tests::live2_05_grpc_complete_without_result_stores_null`, `queue_service::tests::complete_without_result_is_sql_null_not_empty_object`.
- **Cancelling a workflow retries a deadlock instead of answering `500`.** Since `update_workflow_progress` runs on `cancelled` steps, the scheduler's dependency sweep locks a workflow's jobs and then the workflow, while `POST /workflows/{id}/cancel` locks the workflow and then its jobs. Postgres aborts one side of that cycle; the cancel transaction is now retried up to three times on `40P01`.
- **The dependency sweep skips children that are already runnable.** The scheduler recomputed `check_job_dependencies_met` (two queries a row) for every pending child with a parent, every tick; it now runs only for children whose flag is not `TRUE` or that have `job_dependencies` rows.
- **A realtime queue filter is limited to 100 characters, not 100 bytes**, like queue names everywhere else (`GET /events?queue=`, the WebSocket `subscribe` command). Test: `realtime::tests::test_queue_filter_counts_characters_not_bytes`.
- **Note for Python and Go realtime users:** their WebSocket clients send a lowercase `subscribe` command, which earlier versions ignored, so those connections received every event of the organization. Subscriptions now take effect: once a connection has one, events of other queues and events without a queue (worker and system events) are no longer sent to it.
- **gRPC `Enqueue` rejects a negative `max_retries`** (R0126-LIVE2-06). `-5` was stored as the queue default of 3 although REST answers `400` for anything outside 0-100. It is now `INVALID_ARGUMENT` ("Max retries must be between 0 and 100"); `0` stays "queue default" because proto3 cannot tell an omitted `int32` from `0`. Test: `r0126_grpc_parity_tests::live2_06_grpc_enqueue_rejects_negative_max_retries`.
- **A live lease mismatch is reported as one on gRPC** (R0126-LIVE2-07). `Complete`, `Fail` and `RenewLease` (and their `ProcessJobs` forms) answered "Lease expired" for a wrong `lease_id` while the real lease was still live; REST says "lease_id does not match the job's current lease; this worker no longer holds it". gRPC now uses that text (still `FAILED_PRECONDITION`, `LEASE_EXPIRED` in `ProcessJobs`); an expired lease still says "Lease expired", and expiry wins when the token is also wrong, as on REST. Tests: `r0126_grpc_parity_tests::live2_07_grpc_lease_mismatch_message_matches_rest`, `queue_service::tests::processing_lease_miss_distinguishes_a_live_mismatch_from_expiry`.
- **gRPC `Heartbeat` rejects an unknown worker status** (R0126-LIVE2-08). An unknown `status` was rewritten to `healthy` and written over a real `degraded`. It is now `INVALID_ARGUMENT` ("Status must be one of: healthy, degraded, draining, offline"), the text and set of REST; an empty status still keeps the stored one. Tests: `r0126_grpc_parity_tests::live2_08_grpc_heartbeat_rejects_unknown_status`, `worker_service::tests::test_requested_heartbeat_status`.

### Documentation

- `docs/openapi.yaml` and the guides: a retry waits as `scheduled`; the queue-name rules of schedules, workflows and incoming webhooks; `POST /auth/validate` and `GET /auth/me` semantics, the `503`, and durable logout; the WebSocket command shapes and OR semantics; `GET /events` ending with an `error` event; the key's rate limit running before the organization's and the `0` override; job-history `retry_scheduled` rows written by the lease-expiry, offline-worker and deregister requeues; gRPC registration, `Complete` result, `max_retries`, lease-mismatch and heartbeat rules; deregister keeping live leases.
- Knowledge base: `dataflows/auth.md`, `dataflows/jobs-queue.md`, `dataflows/billing-stripe.md`, `dataflows/grpc-rest.md`, `dataflows/webhooks.md`, `contracts/invariants.md` #36, `MAINTENANCE.md`, and findings R0126-BILL-01..06, R0126-AUTH-01, -02, -04, -05, R0126-JOBS-01..05, R0126-RT-01..05, R0126-LIVE-01..03 and R0126-LIVE2-01..08.

---

## [0.1.125] - 2026-10-15

Four small API fixes from the V2 production QA report and the documentation it asked for. No migration, no new route. One response body changes (see "Fixed"): schedule-history `status` and `completed_at` now follow the job.

### Security

- **rustls 0.23.46** fixes RUSTSEC-2026-0346, RUSTSEC-2026-0347, RUSTSEC-2026-0348 and RUSTSEC-2026-0349 (`Cargo.lock` only; `cargo update -p rustls --precise 0.23.46`), so `cargo audit --ignore RUSTSEC-2023-0071` stays clean.

### Fixed

- **`GET /api/v1/schedules/{id}/history` no longer says `completed` while the job is still `pending`** (QA V2 M-V2-2). The stored run status only means "the job was enqueued", and the response used to repeat it, with `completed_at` equal to `started_at`. `status` and `completed_at` now come from the job the run enqueued: `pending` or `scheduled` gives `pending`, `processing` gives `running` (both with `completed_at: null`), `completed` gives `completed`, and `failed`, `deadletter` or `cancelled` gives `failed` (with the job's `completed_at`, or the run's when the job has none). A run with no job (nothing was enqueued, for example a daily-limit refusal, or retention removed the job) keeps its stored status and time. Only `pending`, `running`, `completed` and `failed` are sent, as the SDK enums say; `job_status` is still the job's raw status; the stored `schedule_runs.status` is unchanged. Tests: `schedules::tests::test_effective_run_outcome_*`, `r0125::r0125_schedule_history_follows_the_enqueued_job` (Docker); `qa_regression_tests::worker_outcomes_retry_budget_and_schedule_history` now expects `pending`.
- **`GET /api/v1/events/jobs/{id}` answers 404 for a job that is not the caller's, before it streams** (QA V2 L-V2-2). A job of another organization or an unknown id used to get `200` and an event stream that only said `: connected`, which told a caller whether a job id exists. The job is now looked up in the caller's organization and queue scope first and a miss is the same `404 NOT_FOUND` ("Job not found") as `GET /jobs/{id}`, before a connection slot is taken. The sibling `GET /api/v1/events/queues/{name}` had the same gap for a queue outside the key's queue scope (a `200` stream that closed at once); it now answers the `403` of the REST queue routes. A queue inside the scope that holds no jobs yet still streams. Tests: `r0125::r0125_job_stream_refuses_foreign_and_unknown_jobs_before_streaming`, `r0125::r0125_queue_stream_refuses_a_queue_outside_the_key_scope` (Docker); `w5_realtime::w5_int_prefix_key_realtime_streams_follow_the_scope` expects 404 and 403.
- **Not changed: `job_type: ""` on `GET /api/v1/jobs/dlq`** (QA V2 L-V2-3). The summary reads `payload.job_type` (there is no column), so a job whose payload names no type shows `""`; the published SDKs rely on that. It is now documented, and covered by `r0125::r0125_job_summaries_carry_the_payload_job_type` (Docker).
- **A body without a JSON content type gets a clean message** (QA V2 L-V2-5). A `text/plain` (or no) `Content-Type` on a JSON route is still `400` with code `INVALID_JSON`, but the message was the stray fragment `body: application/json` plus a backtick, because the extractor's text was cut at its first `: `. It is now ``Expected request with `Content-Type: application/json` `` (detail field `Content-Type`, detail code `invalid_content_type`). Status codes are unchanged. Tests: `validation::tests::test_parse_missing_content_type_keeps_the_whole_message`, `r0125::r0125_missing_json_content_type_has_a_clean_message` (Docker).

### Documentation

- `docs/openapi.yaml` and `docs/guides/api-usage.md`: how the schedule-history `status` and `completed_at` follow the job; that a `429` is either `RATE_LIMIT_EXCEEDED` (has `Retry-After`) or `QUOTA_EXCEEDED` (a plan limit: no `Retry-After`, the body names the `resource` and has `upgrade_to` when a higher plan exists); the new `404` / `403` of the job and queue event streams; `job_type` of a job summary is `""` when the payload names no type.
- `GET /api/v1/webhooks/deliveries` is the INBOUND request log of `POST /api/v1/webhooks/{org_id}/custom` (empty for an organization that only sends webhooks); outgoing deliveries are at `GET /api/v1/outgoing-webhooks/{id}/deliveries`. Stated in `docs/openapi.yaml` and `docs/guides/webhooks.md`.
- Knowledge base: `dataflows/jobs-queue.md`, `dataflows/auth.md`, `contracts/invariants.md` #36, `MAINTENANCE.md` and findings QAV2-M2, QAV2-L2, QAV2-L3, QAV2-L5.

---

## [0.1.124] - 2026-10-13

Dependency security updates, three small API fixes and a correct version label on the `main` image. No migration, no new route; response bodies keep their shape (one new response header).

### Security

- **quinn-proto 0.11.19** fixes RUSTSEC-2026-0338, RUSTSEC-2026-0339, RUSTSEC-2026-0340, RUSTSEC-2026-0341 and RUSTSEC-2026-0342. The crate is listed in `Cargo.lock` as `reqwest`'s optional HTTP/3 dependency but is not compiled into the server (`cargo tree -i quinn-proto --target all` prints nothing); the lockfile is updated so `cargo audit` stays clean.
- Patch updates from Dependabot #50: tokio 1.53.2, config 0.15.27, thiserror 2.0.21, uuid 1.28, redis 1.7.1, lazy_static 1.5.1 and tokio-test 0.4.6 (dev).

### Fixed

- **`GET /api/v1/webhooks/deliveries` has a paging hint.** The inbound webhook log returned a bare array with nothing saying whether another page follows. It now sends the `X-Has-More` response header (`true` or `false`) exactly like `GET /jobs` and `GET /jobs/{id}/history`: the handler reads one row past `limit` and drops it, so the body is still the same bare array. The header is already in the CORS expose list, so the dashboard can read it cross-origin. `docs/openapi.yaml` documents it. Test: `r0124::r0124_inbound_webhook_log_sends_x_has_more` (Docker).
- **`POST /api/v1/organizations/generate-slug` no longer offers a reserved or an empty slug** (W9-R2). A name such as `Admin` or `API` came back as `admin` or `api`, which `check-slug` reports as reserved and signup refuses; such a base now gets the same random suffix a taken slug gets (`admin-1f2e3d`), and so does a base shorter than 3 characters (`AB` gives `ab-1f2e3d`). A name with no ASCII letter or digit (`!!!`, `日本語`) used to give `""`; it now gives `org-` and the suffix. Generated slugs are at most 50 characters (the base used to be cut at 80, plus the suffix). A name that merely contains a reserved word (`Admin Tools` gives `admin-tools`) is unchanged. Tests: `organizations::tests::test_generate_slug_*`, `r0124::r0124_generate_slug_never_offers_a_reserved_or_empty_slug` (Docker).
- **`GET /api/v1/organizations/check-slug` applies the signup length** (W9-R1). It accepted 1-100 characters after the trim while website signup and `POST /organizations` take 3-50, so a short or long slug was green at the pre-check and a `400` at signup. It now answers `valid: false` with `error: "Validation failed: Slug must be 3-50 characters"` (the signup request's message, in the form of check-slug's other format errors) for a trimmed, lower-cased slug shorter than 3 or longer than 50, and the `suggestion` it offers for a reserved or taken slug is cut to fit in 50. What signup and `POST /organizations` accept is unchanged. Tests: `organizations::tests::test_check_slug_length_matches_signup`, `r0124::r0124_check_slug_applies_the_signup_length` (Docker); `docs_contract_tests::signup_slug_rules_agree_is_recorded` pins the knowledge-base entries.
- **Website signup checks the slug length after the trim.** `POST /api/v1/auth/signup/complete` counted the
  slug as sent (3-50) and then trimmed it, so padding let a shorter slug through: three spaces passed as 3
  characters and were stored as an empty slug. `normalize_signup_slug` now refuses a trimmed slug outside 3-50
  with the request's own message ("Slug must be 3-50 characters"), before the signup token is consumed.
  Production completes signup only through the website, which trims first. Test:
  `email_login::tests::test_signup_slug_length_is_checked_after_the_trim`.

### Changed

- **The `main` image's version label is the package version.** `docker/metadata-action` takes `org.opencontainers.image.version` from the first tag, so the `:latest` images were labelled `latest-arm64` / `latest-amd64`. `release.yml` now reads the version in a step and passes it as a label: the `Cargo.toml` version for `main` builds, the tag's version (`v0.1.124` gives `0.1.124`, as `{{version}}` does) for tag builds. `flavor: latest=false`, the revision label and the `:latest` manifest handling are unchanged.

---

## [0.1.123] - 2026-10-12

Wave 9, from the final production verification of waves 3-8 (2026-10-12): one runtime fix (a website signup can no longer take a reserved slug), the findings that are documented or deferred rather than fixed, and a test that pins those statements to the code. No migration, no new route and no change to an API response shape.

### Fixed

- **Website signup took reserved slugs** (FESF-17, backend half). `POST /api/v1/auth/signup/complete` checked only the characters and the hyphens of the slug and never read `RESERVED_SLUGS`, so a signup could create an organization called `admin`, `api` or `dashboard`, names that `POST /organizations` has always refused. The slug was already trimmed, lower-cased and checked for characters and hyphens before the one-time signup token is consumed; the reserved-name check is the only new rule, and `normalize_signup_slug` now holds all of them: a reserved name is a `400 VALIDATION_ERROR` ("This slug is reserved and cannot be used"), and the same token still completes the signup with another slug. `GET /organizations/check-slug` already reported these names as reserved, which is what the website pre-checks. Organizations that already exist are untouched, and `docs/openapi.yaml` documents the `400`. Left as it was: `POST /organizations` also requires a leading letter and no `--` (`SLUG_REGEX`), signup does not, and the website itself suggests slugs that start with a digit (`3m-labs-x7k2q9`), so requiring it would turn a green pre-check into a failed signup (owner decision, recorded with FESF-17 in the knowledge base). Tests: `email_login::tests::test_signup_slug_*` and `test_complete_signup_checks_the_slug_before_it_consumes_the_token` (no Docker), `w9_signup::w9_signup_refuses_reserved_slugs_and_keeps_the_token` (Docker).

### Security

- Test fixtures no longer carry literals that secret scanners report as leaked keys: the production-config test builds its JWT secret at runtime, and so does the inbound-webhook log test for its token. Neither value was ever a real credential (the production JWT secret was checked to differ).
- The development gRPC TLS pair `certs/grpc-key.pem` / `certs/grpc-cert.pem` is removed from the tree. Production never used it (its Compose stack generates its own keypair in the `grpc_tls` volume, confirmed different on the host); `certs/README.md` shows how to generate a throwaway local pair.

### Documentation

Documentation, knowledge base and tests for what wave 9 does not fix in code.

- **gRPC payloads and results are `google.protobuf.Struct`** (BEGRPC-05, remainder, now `open (documented)`). `docs/guides/grpc-server.md` says that a payload or result that is not a JSON object (an array, a string, a number, a boolean or `null`) reaches a gRPC worker with the field absent, that every number a worker receives is a double (`{"n": 42}` arrives as `42.0` in Python, Go and PHP and as `42` in JavaScript; whole values below 2^53 are exact, and an integer of 2^53 or more can be rounded), and that REST keeps both; use REST or wrap the value. Only the other direction, a Struct a client sends in `Enqueue` or `Complete`, is stored as a JSON integer when it is whole and below 2^53 (0.1.119). The fix needs new proto fields and is not made here.
- **`POST /workflows` is documented as `200`** (BEFLOW-23, status half). `docs/openapi.yaml` said `201`; the handler answers `200`, so the document now matches what callers see today. The documented `GET /workflows/{id}` shape (`WorkflowResponse`) still differs from the real body (`progress`, `jobs`, `dependencies`) and stays open in the knowledge base. The OpenAPI drift check is unchanged and passes (105 operations).
- **`jobs_partitioned` is fenced off** (BEJOB-17, deferred). A warning in the operations guide, the architecture guide and the knowledge base: the table is empty scaffolding, and the "swap tables" notes in migration `20241209000009` would break idempotency (its index is unique per key *and* `created_at`, so `ON CONFLICT (organization_id, idempotency_key)` has no index to use), and the copy would fail on missing columns and drop the foreign keys, CHECKs and triggers. The migration is untouched.
- **Scale costs are recorded as deferred** (BEJOB-21). Measured at 320k `jobs` rows: three sweep `UPDATE` scans of about 47 ms each every 10 s, one history `INSERT` per job in a 100-job `dequeue_batch`, and whole-organization scans in `GET /queues` and `GET /jobs/stats`. Production holds about 130k jobs, so nothing is user-visible; the work is scheduled after the SDK wave.
- **Two signup-slug differences are recorded, not fixed** (W9-R1, W9-R2, open P3). `GET /organizations/check-slug` accepts 1-100 characters while the signup request and `POST /organizations` take 3-50, so a very short or very long slug the pre-check calls valid can still be a `400` at signup (the signup token stays usable); and `POST /organizations/generate-slug` does not read `RESERVED_SLUGS`, so a name such as `Admin` yields a slug that signup refuses. Both predate 0.1.123; the `normalize_signup_slug` doc comment says so instead of claiming that every green check signs up. `docs/openapi.yaml` now documents the `401` and `409` of `POST /auth/signup/complete`.
- **`tests/docs_contract_tests.rs`** (no Docker needed) pins these statements to the code, so a later change to the behaviour has to update the documents with it.

---

## [0.1.122] - 2026-10-12

Wave 8 of the 2026-10-10 bug hunt, the feature quick wins QW8-QW16 of the
features review (QW13 is dashboard-only): rate-limit headers, server-side job
list filters, the job history route, worker job counters, four new
outgoing-webhook events with Slack, Discord and Teams formats, the inbound
webhook log, and a CI check that the router and `docs/openapi.yaml` list the
same endpoints. Review found three problems before release, all fixed here: the
unit of the rate-limit reset header (W8-R1), the cost of the job-type search
(W8-R2) and a lock-order deadlock in the worker counter trigger (W8-R3).

### Upgrade notes

- **The API change is additive.** Two new routes (`GET /jobs/{id}/history`,
  `GET /webhooks/deliveries`), new optional list parameters, new response
  fields and headers, four new event names. Response bodies keep their shape
  (the job lists are still a bare array) and existing outgoing webhooks keep
  sending the signed JSON envelope byte for byte. Three existing calls behave
  differently:
  - `GET /jobs?status=failed,deadletter` was a `400`; it is a status list now.
  - `q`, `job_type`, `created_after` and `created_before` on `GET /jobs` and
    `GET /jobs/dlq` were ignored, like any unknown parameter; they filter now,
    and an invalid value is a `400` (QW12).
  - A job list the database cannot answer within 5 s is stopped and answers
    `400 QUERY_TIMEOUT`, where it used to run until the 30 s request timeout cut
    it off (the statement kept running in the database). Set
    `DATABASE_LIST_STATEMENT_TIMEOUT_MS` to change the 5000 ms default (W8-R2).
- **`X-RateLimit-*` response headers exist now** (QW9). Authenticated responses
  that went through the plan rate limiter carry `X-RateLimit-Limit`,
  `X-RateLimit-Remaining`, `X-RateLimit-Reset` and `X-RateLimit-Scope`.
  **`X-RateLimit-Reset` is a Unix time in seconds**, the moment
  `X-RateLimit-Remaining` next goes up (the current time while the bucket is
  full); on a `429` it equals the body's `reset_at`, and `Retry-After` is still
  the wait in seconds. The first draft sent the wait in seconds, which all four
  SDKs parse as an epoch and would have shown as January 1970; that was caught
  in review and never released (W8-R1). The headers are left out when no
  rate-limit check ran or it was skipped (public and admin routes, Redis not
  configured, Redis failing with `RATE_LIMIT_FAIL_CLOSED` off, the fail-closed
  `Rate limit unavailable` answer), so clients must treat them as optional.
- **A browser can read them now.** The CORS layers expose
  `X-RateLimit-Limit`, `-Remaining`, `-Reset`, `-Scope`, `Retry-After`,
  `X-Request-Id` and `X-Has-More`; before, no response header was exposed and a
  cross-origin dashboard could not read `Retry-After` either.
- **New webhook events.** `job.deadlettered`, `job.retried`,
  `workflow.completed` and `workflow.failed` can be subscribed to with the
  existing create and update calls (QW8). `job.deadlettered` is sent next to
  every `job.failed` whose `data.status` is `deadletter`; `job.retried` once per
  job that `POST /jobs/{id}/retry`, `POST /jobs/dlq/retry` or `POST
  /workflows/{id}/retry` puts back to `pending`. **`workflow.completed` and
  `workflow.failed` are announced at most once**: a scheduler pass every 10 s
  claims the workflows that ended, marks them announced, commits, and only then
  hands the events to the in-memory delivery queue. No outcome is sent twice,
  whichever instance runs the pass, but an outcome is lost when
  - the process stops between that commit and the delivery being recorded;
  - the delivery queue (or the webhook's share of it) is full, so the event is
    dropped and counted in `spooled_outgoing_webhook_deliveries_dropped_total`,
    or recording the delivery fails;
  - the workflow is retried (`POST /workflows/{id}/retry` clears
    `completed_at`) before the next pass sees it, so a workflow that fails and
    is retried within about 10 s never announces that `workflow.failed`, only
    the outcome it reaches afterwards;
  - the outcome is more than an hour old when a pass first sees it (no
    scheduler ran for that long); everything that ended before this release is
    never announced either.

  A pass announces at most 500 outcomes, the rest follow on the next pass. A
  cancelled workflow sends neither event. Treat the event as a prompt and
  confirm with `GET /workflows/{id}`; making it at-least-once needs a durable
  outbox (W8-R4).
- **Outgoing webhooks take a `format`** (QW14): `json` (the default, and every
  existing webhook), `slack`, `discord` or `teams`. A chat format sends one
  short message built from the event, so the incoming-webhook URL of the chat
  service can be used as it is; `X-Spooled-Signature` signs the bytes actually
  sent. The Teams format is the legacy `MessageCard` of Office 365 connector
  webhooks; Teams Workflows (Power Automate) URLs expect an Adaptive Card and
  reject it.
- **`GET /webhooks/deliveries` is the inbound webhook log** (QW11): the accepted
  requests to `POST /webhooks/{org_id}/custom`, newest first. Unrestricted API
  keys only, a queue-scoped key gets `403 ACCESS_DENIED`. Entries older than
  this release have `null` `job_id` and `status`.
- **Workers report `jobs_processed` and `jobs_failed`** (QW15). They start at 0
  with this release: past failures cannot be attributed. They are kept by a
  database trigger and only count outcomes a worker reported while it held the
  lease; sweep releases and the server-side dead-letter of a job too large for
  a gRPC message are not counted (details under Workers).
- Eight new migrations run at startup, two of them `CREATE INDEX CONCURRENTLY`
  (listed below). The index builds do not block reads or writes but wait for
  transactions that were already open, so a long-lived or idle session delays
  startup; `20261014110000` takes a short lock on `jobs` and `workers`. Run the
  checks in `docs/guides/deployment.md`, "0.1.122 checks", after the rollout.
- No new Prometheus series. The new events share the delivery queue, its bounds
  and its drop counter with the existing ones.

### Rate limiting

- **Headers from the limiter the request was counted against** (QW9). With the
  organization's token bucket, `Limit` is the plan burst (Free 10, Starter 50,
  Pro 200, Enterprise 1000, or `custom_limits.rate_limit_burst`), `Remaining` the
  whole tokens left after this request, `Reset` the time the next whole token
  arrives (now, when the bucket is full), `Scope` `organization`. With an API
  key's own `rate_limit` (requests per minute, a fixed window), `Limit` is that
  value, `Reset` the start of the next window and `Scope` `api_key`. When both
  apply, the one that runs out first is reported: fewer requests remaining, and
  on a tie the later reset.
- **A `429` carries the same headers** with `Remaining` 0, `Retry-After` as
  before, and `X-RateLimit-Reset` and the body's `reset_at` taken from one clock
  reading, so they are equal (W8-R1). The public and admin limiters still answer
  with `Retry-After` only; their `429` bodies are unchanged. All the `429`
  builders in `plan_rate_limit.rs` now share one helper.
- **Token bucket script.** The Lua script behind `check_token_bucket` also
  returns the milliseconds until the next whole token (`TokenBucketResult::next_token_ms`).
  The script has a new SHA (`EVALSHA` falls back to `EVAL` on `NOSCRIPT`), and
  the bucket's hash fields are unchanged, so old and new replicas share buckets
  during a rolling deploy. gRPC callers ignore the new field.
- **CORS exposes the headers** listed in the upgrade notes, on both the
  production and the development layer (`cors_exposed_headers` in
  `src/api/mod.rs`).

### Jobs API

- **Server-side list filters** (QW12). `GET /jobs` takes `status` as one status
  or a comma list (case-insensitive, blanks and repeats ignored, an unknown
  entry a `400` that names it), `q`, `job_type`, `created_after` (inclusive) and
  `created_before` (exclusive), the last two as RFC 3339 (a `+` offset that
  arrived as a space is read as `+`; `created_after` not before `created_before`
  is a `400`). `q` is trimmed, at most 255 bytes, free of NUL, and matches
  case-insensitively a job whose **id starts with it**, whose `queue_name`
  contains it or whose `payload.job_type` contains it; `%` and `_` match
  themselves. `job_type` is an exact match of at most 255 bytes. All filters
  combine with AND and with `queue_name`, `tag` and the key's queue scope.
  `GET /jobs/dlq` takes the same filters except `status`, which it still
  ignores. The order is unchanged (`created_at DESC`, then id).
- **`X-Has-More`** on `GET /jobs`, `GET /jobs/dlq` and `GET /jobs/{id}/history`:
  `true` when another page follows. The list fetches one row past the page, the
  body stays a bare array, and `limit` is still capped at 100.
- **The job-type search is bounded and indexed** (W8-R2). The first version of
  `q` and `job_type` walked `idx_jobs_org_created` through every job of the
  organization and read each payload from TOAST: on 130,000 jobs of ~3 KB
  payloads, `job_type=X` took 381 ms and a `q` search 466 ms, with no timeout.
  - New index `idx_jobs_org_job_type` (organization, `payload->>'job_type'`,
    `created_at DESC`), partial on `octet_length(payload->>'job_type') <= 255`
    so a long free-text type can neither fail the build nor the insert of such
    a job. `job_type=X` reads it: 0.12 ms. A job without a job type is not in
    it.
  - `q` never reads a payload. Its job-type part first resolves, by a skip scan
    of that index, the organization's matching job types, then probes each type
    through the index and unions the result with the id / queue part: 54 ms.
    **That part sees only the first 1,000 distinct job types** of the
    organization in sort order, each at most 255 bytes. A job whose type is
    beyond that, or longer, is still found by `job_type` (exact, up to 255
    bytes), by its id prefix and by its queue.
  - The queries repeat the index predicate verbatim; the planner only uses a
    partial index whose predicate the query implies.
- **List statement timeout** (W8-R2). `GET /jobs` and `GET /jobs/dlq` run in a
  read-only transaction with `SET LOCAL statement_timeout`
  (`DATABASE_LIST_STATEMENT_TIMEOUT_MS`, default 5000; `0` is refused at
  startup because Postgres reads it as no timeout). Postgres cancels the
  statement itself, which also bounds a request whose client went away. A list
  it stopped is `400 QUERY_TIMEOUT` ("narrow it with `queue_name`, `status`,
  `job_type`, `created_after` or `created_before`, or a longer `q`"), not a
  5xx: the same list would only time out again, and the SDKs retry 5xx and count
  them toward their circuit breaker. `LOCAL` ends with the transaction, so the
  setting never reaches the next user of the pooled connection or a
  transaction-mode PgBouncer client. Any other database failure stays a `500`
  without SQL text.
- **`GET /jobs/{id}/history`** (QW10). The recorded `job_history` events of a
  job, oldest first (`order_dir=desc`, alias `order`, for newest first), with
  `limit` (default 100, 1 to 500), `offset` and `X-Has-More`. Another
  organization's job, an unknown id and a queue outside the key's scope are all
  `404`, as for `GET /jobs/{id}`. `worker_id` is the column or else the
  `worker_id` the claim wrote into `details`. Events exist only where code
  writes them: REST claim (`processing`), REST complete (`completed`), REST
  fail (`retry_scheduled`, `deadlettered`) and the scheduler's dead-letter
  sweeps (`deadlettered`). `QueueManager::enqueue` would write `created`, but
  no REST or gRPC handler calls it. **The history is sparse for jobs that go
  through gRPC, and no job has a `created` event** (F12, Phase 2).
- **The status of `job.failed` comes from the transition.** `POST
  /jobs/{id}/fail` used to read the job's status back after the commit; by then
  a retry may have been claimed again or a dead-lettered job retried, and the
  `job.failed` event (and the `job.deadlettered` it implies), the realtime
  events and the metrics were skipped or carried the wrong status. They use the
  status the fail transaction set.
- **`job.retried` on every manual retry.** `POST /jobs/{id}/retry`, `POST
  /jobs/dlq/retry` (one event per job that left the DLQ) and `POST
  /workflows/{id}/retry` send it after the commit, with `old_status` and a
  `source` of `job_retry`, `dlq_retry` or `workflow_retry`. The workflow retry
  statement is now `UPDATE ... FROM` so it can return each job's previous
  status; its predicate is unchanged.

### Workers

- **`jobs_processed` and `jobs_failed`** on `GET /workers` and `GET /workers/{id}`
  (QW15; the backend half of FEAT B7, the dashboard's `Processed 0 / Failed 0`).
  `workers.jobs_processed` and `workers.jobs_failed` are `BIGINT NOT NULL
  DEFAULT 0`, written only by the trigger `trigger_count_worker_job_outcome` on
  `jobs`, never by application code, so REST, gRPC and any path added later
  count alike. A move out of `processing` counts for `OLD.assigned_worker_id`
  when the lease was still live (`OLD.lease_expires_at > now()`): to `completed`
  adds to `jobs_processed`; to `failed`, `deadletter`, or back to `pending` /
  `scheduled` with a raised `retry_count` (a scheduled retry) adds to
  `jobs_failed`. The counters are disjoint: a job that fails twice and then
  completes adds 2 and 1.
- **What is not counted.** Every worker call needs a live lease and every sweep
  an expired one, so lease-expiry recovery and the offline-worker release and
  dead-letter never count as the worker's failure. A release that keeps
  `retry_count` (deregistration, an undelivered gRPC claim) counts nothing, and
  neither does the gRPC dead-letter of a job too large for a gRPC message: that
  is the server's decision, so its transaction first expires the lease
  (`lease_expires_at = now()`) and then dead-letters the job. Counts survive a
  re-registration of the same worker id; workers that existed before the
  release start at 0.
- **Deadlock found before release (W8-R3).** The first version was an ordinary
  AFTER trigger. AFTER triggers run in name order, so it fired before
  `trigger_update_dependent_jobs` and `trigger_update_workflow_progress` and a
  settling transaction locked the job row, then the worker row, then the job's
  dependents. With `dependency_mode` `any`, a worker completing a job at the
  same moment as a dependent it was already running deadlocked: 225 of 300
  rounds of a two-session race. The trigger is now a **constraint trigger,
  `DEFERRABLE INITIALLY DEFERRED`**: its `WHEN` clause is still checked at the
  row update, on that update's old and new rows, but the counting `UPDATE` runs
  at `COMMIT`, so the worker row is the last lock a transaction takes (0 of 300
  rounds). A failure in the counting update now fails the `COMMIT` instead of
  the statement. Never make the trigger immediate again.
- **Cost.** An `UPDATE` that does not set `status` never fires it, and for one
  that does the `WHEN` clause is checked without calling the function (20,000
  lease renewals: 1,048 ms with and without it). A counted transition adds one
  primary-key update of the worker row at commit: one completion per
  transaction on PostgreSQL 16, 8 clients over 200 workers, 8,963 vs 10,094 tps
  (about 11%). Completions of one worker id serialize on its row for the length
  of the commit: 8 clients on one worker, 8,797 vs 10,217 tps.

### Webhooks

- **New events** (QW8). The `outgoing_webhook_events_check` constraint is
  replaced by a superset (a webhook still cannot subscribe to an unknown
  event) and `VALID_WEBHOOK_EVENTS` has the four names; see the upgrade notes
  for what each sends. `data` of `job.deadlettered` is that of the
  `job.failed` it follows (`job_id`, `queue_name`, `status: "deadletter"`,
  `error`); `job.retried` has `job_id`, `queue_name`, `status: "pending"`,
  `old_status` (`failed`, `deadletter` or `cancelled`), `source` and, for a
  workflow job, `workflow_id`; `workflow.completed` / `workflow.failed` have
  `workflow_id`, `name`, `status`, `total_jobs`, `completed_jobs`, `failed_jobs`,
  `created_at`, `started_at`, `completed_at` and `metadata`.
- **`job.deadlettered` is derived, not emitted.** The dispatcher
  (`OutgoingWebhookService::spawn_dispatch` and `dispatch_event`) queues it for
  any `job.failed` whose `data.status` is `deadletter`, so REST fail, gRPC
  `Fail` and `ProcessJobs`, gRPC lease expiry, the oversized-job dead-letter and
  both scheduler sweeps send it once per transition, and so does any path added
  later. **No caller may send `job.deadlettered` itself** (it would arrive
  twice), and a path that retries a job must not use `status: "deadletter"`. It
  queues after the `job.failed` it follows, so with the delivery queue almost
  full the original wins the last slot.
- **Workflow outcomes** are announced by the scheduler at the end of the
  10-second dependency pass (`announce_workflow_outcomes`), one statement that
  claims the `completed` / `failed` workflows whose `completed_at` differs from
  the new `workflows.announced_completed_at`, copies the one into the other and
  returns them, `FOR UPDATE SKIP LOCKED`. It covers both ways a workflow ends,
  the progress trigger on `jobs` (which runs inside the settling transaction,
  where no webhook can be sent) and the terminate sweep, and a retry clears
  `completed_at`, so the next outcome is announced again. The partial index
  `idx_workflows_unannounced_outcome` has the statement's predicate verbatim.
- **Formats** (QW14). `slack` sends `{"text"}` in mrkdwn with `&`, `<` and `>`
  escaped, so a value cannot form a link or an `<!channel>`; `discord` sends
  `{"content"}` of at most 2,000 characters with markdown escaped and
  `allowed_mentions: {"parse": []}`, so an `@everyone` in an error text pings
  nobody; `teams` sends a `MessageCard` with the title, the event as `text` and
  the fields as facts (green, red or blue by event). The message shows these
  `data` fields when present, in this order: `name`, `workflow_id`, `job_id`,
  `queue_name`, `schedule_id`, `worker_id`, `hostname`, `status`, `old_status`,
  `source`, `completed_jobs`, `failed_jobs`, `total_jobs`, `error`, `reason`,
  `message`; a value is cut at 300 characters. The body is rendered at delivery
  from the stored envelope, headers are unchanged, the delivery history keeps the
  envelope, a manual retry renders with the webhook's current format, and
  `POST /outgoing-webhooks/{id}/test` sends the chat format too (Slack and
  Discord answer `400` to raw JSON). `format` is validated case-insensitively on
  create and update (`400` otherwise) and returned by create, get, list and
  update; on update, omitting it keeps the current one.
- **Inbound webhook log** (QW11). `GET /webhooks/deliveries` returns `id`,
  `provider`, `event_type` (`custom` when the request had none), `matched_queue`,
  `job_id`, `status` (`created` or `duplicate`) and `created_at`, newest first
  (`created_at DESC`, id), with `limit` (default 50, 1 to 100) and `offset`
  and the filters `status`, `since` (RFC 3339, inclusive) and `queue_name`
  (alias `queue`, exact match, at most 255 characters). An invalid filter is a
  `400`. It never returns the payload, a signature or the organization id, and
  only accepted requests are logged (a bad token or an over-limit request
  writes nothing, so unauthenticated traffic cannot grow the table).
  `matched_queue` is now the queue of the job the request resolved to, which
  differs from the request's `queue_name` only for an idempotent replay.
  The existing retention sweep applies.

### Tooling and docs

- **Router vs OpenAPI check** (QW16). `scripts/check_openapi_drift.py` (Python 3,
  standard library only) reads every `.route(...)` in `src/api/mod.rs`, with the
  prefix of the `.nest` that mounts its builder, and every operation under
  `paths:` in `docs/openapi.yaml`, and fails when a routed endpoint is
  undocumented, a documented one is not routed or a path parameter is named
  differently. A construct it cannot read (`any()`, `on()`, `route_service`, a
  nest of a non-local router, `$ref` path items) fails the check instead of
  being skipped. Exceptions live in `scripts/openapi-drift-allowlist.json`, each
  with a reason (empty today). CI has a new `openapi-drift` job (the script's
  self-test, then the check) and the Docker build job waits for it. 105 routed
  and 105 documented operations are in sync. **A new route now needs its
  `docs/openapi.yaml` path in the same change.**
- **OpenAPI** documents `GET /organizations/{id}/members` (the one real gap the
  check found), `GET /jobs/{id}/history`, `GET /webhooks/deliveries`, the list
  filters, `X-Has-More`, `QUERY_TIMEOUT`, the rate-limit headers, the worker
  counters, the four events and `format`.
- **Documentation:** the API usage, jobs, workers, webhooks, operations and
  deployment guides and the README describe all of the above; the guides no
  longer say there are no `X-RateLimit-*` headers.

### Migrations

All eight run at startup, in this order:

- `20261014100000_outgoing_webhook_events_and_format.sql` (replaces the events
  CHECK by a superset, adds `outgoing_webhooks.format` `NOT NULL DEFAULT 'json'`
  with its CHECK)
- `20261014100100_inbound_webhook_delivery_outcome.sql` (adds nullable
  `webhook_deliveries.job_id` and `status`, the status CHECK `NOT VALID`)
- `20261014100200_workflow_outcome_announcement.sql` (adds nullable
  `workflows.announced_completed_at`)
- `20261014100201_workflow_outcome_index.sql` (`CREATE INDEX CONCURRENTLY`
  `idx_workflows_unannounced_outcome`; a single statement outside a
  transaction)
- `20261014100202_workflow_outcome_index_repair.sql` (the `INVALID`-index repair
  for the previous one)
- `20261014110000_worker_job_counters.sql` (`count_worker_job_outcome()`, the
  deferred constraint trigger `trigger_count_worker_job_outcome` on `jobs`, and
  `workers.jobs_processed` / `jobs_failed`)
- `20261014120000_job_type_index.sql` (`CREATE INDEX CONCURRENTLY`
  `idx_jobs_org_job_type`)
- `20261014120001_job_type_index_repair.sql` (the `INVALID`-index repair for the
  previous one)

The two `CREATE INDEX CONCURRENTLY` files carry no `SET lock_timeout`, for the
reason given under 0.1.121: sqlx sends a `-- no-transaction` file as one query
string, which Postgres runs as an implicit transaction block that refuses
`CREATE INDEX CONCURRENTLY`. Both need no lock that blocks reads or writes. A
replica that waits on the migrator's advisory lock can be chosen as the deadlock
victim of an index build: startup then fails once and the repair migration
rebuilds the `INVALID` index on the next start, blocking writes to that table
for the build (about half a second at 130,000 `jobs` rows of ~3 KB payloads).
Production is a single container. The other migrations start with `SET LOCAL
lock_timeout = '5s'`; the ones that add a column take `ACCESS EXCLUSIVE` on the
table for an instant (`webhook_deliveries`, `workflows`, `outgoing_webhooks`,
`workers`; catalog-only, no rewrite), and `20261014110000` first creates the
trigger, which takes `SHARE ROW EXCLUSIVE` on `jobs` (it waits for writers in
flight and blocks new ones while held). On a busy `jobs` table a start can fail
on the `lock_timeout` once and succeed on the next. `20261014110000` is
idempotent: a constraint trigger has no `CREATE OR REPLACE`, so a re-run drops
the trigger first. Rolling back to 0.1.121 is safe: the new columns are unused
there and the widened CHECK is a superset.

### Deferred / known

- **QW8 is done** (the 0.1.121 "Deferred / known" entry is superseded), with the
  at-most-once limits of the workflow events above (W8-R4).
- **Job history is incomplete (F12).** gRPC complete, fail and dequeue write no
  `job_history` rows and no handler writes a `created` row, so
  `GET /jobs/{id}/history` covers REST worker calls and scheduler dead-letters.
- **`q` is not index-backed for its id and queue parts.** The job-type part is
  bounded (first 1,000 types) and the statement timeout bounds the whole list,
  but an organization with a very large `jobs` table can still make a broad `q`
  without a created window answer `400 QUERY_TIMEOUT`. A trigram index would
  need `pg_trgm` and a write cost on every insert.
- **Hot worker row (QW15).** Completions of one worker id serialize on its row
  for the commit, about 8,800 completions a second on a local SSD. If that ever
  binds, move the counters to a sharded side table summed on read; the API
  fields would not change.
- **Counting rules are a product choice**: the counters are disjoint, every
  sweep outcome is excluded (including a dead-letter after a worker crash) and
  there is no backfill.
- **Teams** is the legacy `MessageCard` format; an Adaptive Card format for
  Teams Workflows is not offered yet.
- **`src/webhook/mod.rs` is dead code** (an unused public module whose `INSERT`
  into `webhook_deliveries` names columns that do not exist). Delete or fix it.
- **Clients are cross-repo.** This release is the backend half: using the new
  list filters and `X-Has-More`, the history route, the worker counters, the
  event names and `format` in the dashboard and the SDKs is tracked in those
  repositories, and the backend works without them.
- The 0.1.121 open items (BEJOB-16, BEJOB-19, BEJOB-20, BEFLOW-05, BEFLOW-21 and
  the others) are unchanged.

---

## [0.1.121] - 2026-10-11

Fixes from the 2026-10-10 bug hunt (wave 5): the jobs API, workflows and
schedules, realtime streams, outgoing webhooks, API-key queue scopes and
retention.

### Upgrade notes

- **Several requests that used to answer `200` are now refused.** Check clients
  and scripts for these:
  - `GET /jobs`, `GET /jobs/dlq` and `GET /jobs/stats` answer `400` for an
    invalid `status`, `queue_name`, `tag`, `order_by` or `order_dir`. They used
    to log it and return the unfiltered list. `order_by` takes one of
    `created_at`, `updated_at`, `scheduled_at`, `completed_at`, `priority`,
    `status`, `queue_name`, `retry_count`; a client that passes free-form
    values (an SDK list helper, say) gets a `400` (BEJOB-09, BEJOB-10).
  - `PUT /queues/{name}/config` answers `400` for `max_retries` outside 0-100,
    `default_timeout` outside 1-86400, `rate_limit` outside 1-100000 (it was
    clamped silently) and a queue name that is not 1-100 letters, digits, `-`,
    `_` or `.`, or that starts with `.` or `-` (BEJOB-04).
  - `POST /jobs/bulk` answers `400`, not `200` with every item failed, when no
    item is valid, a batch default is out of range or the database refuses a
    value (BEJOB-05).
  - `POST /jobs` answers `400` for an `expires_at` that is not in the future or
    not later than `scheduled_at` (BEJOB-23).
  - `POST /jobs/{id}/complete`, `/fail` and `/heartbeat` without `lease_id`
    answer `422 VALIDATION_ERROR`, not `409 LEASE_EXPIRED` (BEJOB-18).
  - Also `400`: a repeated key in a workflow job's `depends_on` (BEFLOW-16), a
    self or circular edge on `POST /jobs/{id}/dependencies` (BEFLOW-22), a cron
    expression whose date never occurs such as `0 0 30 2 *` (BEFLOW-08) and an
    `is_active` list filter that is not a boolean (BEFLOW-18). `POST
    /workflows/{id}/cancel` on a finished workflow is `409` (BEFLOW-21).
- **Retrying a dead-lettered workflow step can be refused by the workflow
  cap.** A retry re-opens the dependents the scheduler cancelled because of the
  step and puts its `failed` workflow back to `running`, which takes one of the
  plan's `max_workflows` slots. `POST /jobs/{id}/retry` answers `429
  QUOTA_EXCEEDED` (resource `workflows`), or `403 feature_disabled` on a plan
  without workflows, when no slot is free, as `POST /workflows/{id}/retry`
  does. `POST /jobs/dlq/retry` retries everything else and lists the held steps
  in the new `skipped_jobs` field; it answers the cap's error only when nothing
  else could be retried (BEFLOW-04, W5-R3).
- **A workflow with a cancelled step no longer ends `completed`.** It ends
  `failed` when a step failed or was dead-lettered, else `cancelled`, as the
  scheduler sweep already closed such workflows (BEFLOW-04, migration
  `20261013100300`).
- **Cron: `*/N` in a day field now has Vixie AND semantics.** A day-of-month or
  day-of-week field that starts with `*` (`*/2` included) counts as
  unrestricted, so `0 0 */2 * 1` means odd days that are Mondays, not odd days
  or Mondays. Only schedules with `*/N` in one day field and a restricted value
  (or another `*/N`) in the other change; a stored `next_run_at` keeps its old
  value until the schedule fires once. Find them with the query in
  `docs/guides/deployment.md`, "0.1.121 checks" (BEFLOW-30).
- **Retention now deletes four more kinds of data.** The 5-minute sweep also
  removes `schedule_runs` older than the plan's history retention (Free 1 day,
  Starter 7, Pro 30, Enterprise 90, or the `custom_limits` override),
  `dead_letter_queue` rows and `failed` / `deadletter` jobs older than the
  plan's job retention (Free 3 days, Starter 14, Pro 30, Enterprise 90), and
  `offline` workers whose last heartbeat is over 7 days old. A failed,
  dead-lettered or cancelled step of a workflow that still exists is kept until
  the workflow itself is purged, so a failed workflow stays retryable; a failed
  job is also kept while a pending, scheduled or processing job waits on it,
  and a worker while a job is still assigned to it. The first passes after the
  deploy work through the backlog gradually: up to 5,000 jobs per statement and
  10,000 rows per statement of the other kinds, every 5 minutes (BEOPS-11,
  BEFLOW-09, W5-R4, W5-R5).
- **Realtime streams end with their session.** The WebSocket closes with code
  `1008` when the access token expires or the session is logged out or revoked,
  and with `1000` after a maximum age of 1 hour, so a dashboard or SDK client
  reconnects about once an hour. The three SSE streams end at token expiry and
  logout too (BEFLOW-13, BEAUTH-19, BEFLOW-12).
- **Outgoing webhook delivery is bounded.** Past the queue bound a new event or
  delivery is dropped and counted instead of piling up in memory, one webhook
  may use at most a quarter of the request slots and of the queue, and per-job
  completion webhooks have their own slots and a per-organization share. At the
  default `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES=64` a single webhook has
  16 requests in flight and 256 queued; raise the setting if a tenant needs
  more. Drops show in four new Prometheus series (see Webhooks) (BEFLOW-10,
  BEFLOW-27, W5-R2).
- **API keys accept `prefix.*` queue patterns.** A `queues` entry can now be
  `orders.*`. Every other use of `*` (`orders*`, `*.eu`, `a.*.b`) is `400
  VALIDATION_ERROR` at create and update; stored keys that hold such an entry
  keep matching nothing, and `docs/guides/deployment.md` has a query that lists
  them (FEAT B2, QW6).
- **A changed billing email waits for its code.** On an organization with a
  verified billing email, `PUT /organizations/{id}` with a new address stores it
  in the new `pending_billing_email`; the verified address keeps working for
  email login until the code sent to the new one is confirmed. The dashboard
  should show `pending_billing_email` and offer the confirmation while it is
  set; until it does, a user who changes the address sees the old one as
  confirmed and has no button for the new one, and nobody is locked out
  (W1-14).
- **gRPC `Register` worker-id conflicts are neutral**, as REST's are: an id held
  by another organization, or by a worker outside a queue-scoped key's queues,
  answers `ALREADY_EXISTS` / `409` with one message that does not say which
  (BEJOB-19). The text "Worker ID already in use" no longer appears.
- Twelve new migrations run at startup, three of them `CREATE INDEX
  CONCURRENTLY` (listed below). The index builds do not block reads or writes
  but wait for transactions that were already open, so a long-lived or idle
  session delays startup. Run the checks in `docs/guides/deployment.md`,
  "0.1.121 checks", after the rollout.

### Jobs API

- **Queue config is validated.** `PUT /queues/{name}/config` checks its body and
  the queue name in the path (see Upgrade notes). The table enforces the same
  ranges with two CHECK constraints, and migration `20261013100100` first
  clamps stored out-of-range rows into range. A stored `default_timeout` of two
  days used to make every enqueue to that queue a `500` (BEJOB-04).
- **Bulk enqueue validates each item.** An invalid item (payload size or NUL
  character, priority outside -100..100, idempotency key over 255 characters)
  is listed in `failed` with its `index` and the reason, and the valid items are
  still created. Batch defaults are range-checked: `default_priority` -100..100,
  `default_max_retries` 0..100, `default_timeout_seconds` 1..86400. A payload or
  tags containing the NUL character is a `400` on single and bulk enqueue
  instead of a `500` (BEJOB-05).
- **A blank `idempotency_key` is no key**, on `POST /jobs` and `POST
  /jobs/bulk`. Such jobs used to collapse onto the organization's first
  empty-key job (BEJOB-06).
- **An idempotent replay is answered first** (`200`, `created: false`), before
  the payload, quota and expiry checks, and charges nothing, for single and bulk
  enqueue; a bulk batch of replays reserves no quota. At the daily cap a job is
  now refused before it is inserted, instead of being inserted, visible to
  workers, and deleted again (BEJOB-07, BEJOB-20 daily-cap part).
- **Queue stats count dead-lettered jobs.** `GET /queues/{name}/stats`
  `failed_jobs_24h` is the number of jobs dead-lettered in the last 24 hours
  (it was always 0) and the new `deadletter_jobs` is the queue's current
  dead-letter count (BEJOB-08, FEAT QW5).
- **List filters and order are honoured.** `status` matches case-insensitively,
  an empty parameter is no filter, and `tag` takes any characters up to 1,024
  bytes (`customer:42`; it allowed only `[A-Za-z0-9_.-]` up to 64). `order_by`
  and `order_dir` work on `GET /jobs` and `GET /jobs/dlq` (`scheduled_at` and
  `completed_at` sort `NULLS LAST`), and every list breaks ties on the job id,
  so `OFFSET` pages no longer repeat or skip rows of a bulk batch (BEJOB-09,
  BEJOB-10, BEJOB-14).
- **Retrying re-opens what the failure cancelled** (BEFLOW-04, W5-R3). A job or
  DLQ retry, in one transaction: resets the job, removes its
  `dead_letter_queue` row, re-opens level by level (up to 100 deep) the
  dependents the dependency sweep cancelled because of it (gated until the job
  completes again; skipped when another dependency would doom them again or
  their workflow is `cancelled`), and recomputes the counters of the affected
  workflows. Only sweep cancellations are re-opened; a job someone cancelled
  stays cancelled. The cancel reasons are now shared constants
  (`DEPENDENCY_CANCEL_REASONS`) used by the sweep and the retry.
- **A heartbeat without `lease_duration_secs` keeps the claimed lease length.**
  It renewed for 30 s, cutting a 600 s claim short. The claim records the
  granted length in the new `jobs.lease_duration_secs` (REST claim, and gRPC
  `Dequeue`, `StreamJobs`, `ProcessJobs` and `RenewLease`), and an explicit
  value becomes the new length. Renewal also uses the database clock now
  (BEJOB-15).
- **`lease_id` is required** on complete, fail and heartbeat (BEJOB-18).
- **DLQ retry and purge.** `POST /jobs/dlq/retry` is no longer refused at the
  daily job cap (it creates no new daily job; the active-jobs cap applies),
  `POST /jobs/dlq/purge` `older_than` compares the time a job was
  dead-lettered, not when it was created, and both statements re-check the
  status on the row they change (BEJOB-22).
- **Documentation:** the guides no longer say idempotency keys expire after 24
  hours (a key lives as long as its job row), no longer document a `cursor`
  parameter that does not exist or a default list limit of 100 (it is 50), and
  show the real queue-stats fields (BEJOB-13).

### Workflows and schedules

- **Workflow steps and the DAG.** `GET /workflows/{id}` jobs carry the payload's
  `job_type` (`"job"` when it has none) and `failed_at` for failed and
  dead-lettered jobs (BEFLOW-19). A workflow turns `running`, with `started_at`
  set, within about 10 s of its first job being claimed (it stayed `pending`
  with no start time until a job finished) (BEFLOW-20).
  `POST /jobs/{id}/dependencies` rejects self and circular edges, rewrites the
  job's `dependency_mode` and `dependencies_met` only when an edge was added,
  and an omitted `dependency_mode` keeps the job's own instead of resetting it
  to `all` (BEFLOW-22).
- **Cancelling a finished workflow is a `409`.** It used to overwrite the
  workflow's `completed` / `failed` outcome and `completed_at` (BEFLOW-21).
- **Cron.** A date that never occurs (`0 0 30 2 *`, `0 0 31 4 *`) is a `400` at
  create and update; such a schedule used to be stored with `next_run_at: null`
  and never fire, after burning 525,600 loop iterations on the request thread.
  A day that cannot match is now skipped whole, so rare but valid schedules
  (Feb 29, Feb 29 on a Sunday) resolve in about one step per day. A cron
  expression with no upcoming run is a `400` on update as well (BEFLOW-08). The
  `*/N` day-field rule is in the upgrade notes (BEFLOW-30).
- **`GET /schedules` honours `queue_name`, `is_active` and `offset`**, which the
  Go and Python SDKs send. A filtered call returned every schedule and an offset
  loop re-read the first page forever. Newest first, ties broken by id
  (BEFLOW-18).
- **Schedule history is purged** after the plan's history retention (BEFLOW-09).

### Realtime

- **WebSocket and SSE end with the session that opened them.** The WebSocket and
  the three SSE streams (`/events`, `/events/jobs/{id}`,
  `/events/queues/{name}`) read `exp`, `jti` and `sid` of the access token they
  were opened with. They end when the API would stop accepting the token (`exp`
  plus the validation leeway) and when a re-check, at most every 2 s, finds the
  session or token revoked (logout), the key revoked or expired, or the
  organization deleted. Before, only the key was re-checked, so a stream opened
  with a dashboard token kept running after logout and past expiry (BEFLOW-13,
  BEAUTH-19).
- **WebSocket close codes and maximum age.** `1008` for an expired or revoked
  token, `1000` after 1 hour, `1011` after an `Error` event when the Redis event
  channel could not be opened or closes (or the authorization lookup failed).
  Before, a socket whose pub/sub link dropped kept answering pings and never
  delivered another event. Clients should reconnect on `1000` and `1011`; with
  Redis down they now reconnect in a loop with backoff instead of holding a
  silent socket (BEFLOW-12).
- **No database query per event.** The WebSocket re-checks authorization at most
  every 2 s before revealing an event, and on every ping (BEFLOW-14).
- **Connection caps no longer leak.** Per-organization counts are Redis sorted
  sets (`realtime_connections:{ws|events|job|queue}:{org}`) scored by a 30 s
  heartbeat; a connection stops counting 90 s after its last heartbeat, so
  replicas killed during a deploy no longer lock an organization out with `429`.
  The old `ws_connections:*` and `sse_connections:*` keys are no longer read and
  expire on their own. During a rolling deploy old replicas still use the
  counters and new ones the sets, so the cap is briefly doubled; the heartbeat
  check uses the application clock, so replica clocks should agree within about
  a minute (BEAUTH-14).
- **`/events/jobs/{id}` and `/events/queues/{name}` are capped** at 100 open
  streams per organization each (`429 RATE_LIMIT_EXCEEDED`). Queue stream
  statistics are computed once per (organization, queue) every 4 s and shared by
  its streams, instead of one full aggregate per stream every 5 s (BEFLOW-15).

### Webhooks

- **Bounded delivery queue.** Outgoing deliveries go through a queue of 16
  deliveries per slot (1,024 at the default) worked by a fixed set of consumers.
  A webhook gets at most a quarter of the request slots and of the queue. Each
  attempt re-reads the webhook, so a delivery stops once the webhook is disabled
  (by the user or by auto-disable), deleted or unsubscribed from the event, and
  uses the current URL and secret. A retry waits without holding a slot
  (BEFLOW-10).
- **New metrics**, sampled on every scrape:
  `spooled_outgoing_webhook_deliveries_dropped_total`,
  `spooled_outgoing_webhook_queue_depth`,
  `spooled_outgoing_webhook_deliveries_in_flight` and
  `spooled_completion_webhooks_dropped_total`. A non-zero drop counter means the
  queue (or one webhook's share) was full (BEFLOW-10, BEFLOW-27).
- **Completion webhooks.** Per-job `completion_webhook` calls share the
  outgoing-webhook HTTP client and connections, but have their own request slots
  and a per-organization lane (a quarter of the slots and of the pending bound),
  so one tenant's backlog to a URL that never answers cannot stall other
  tenants' org webhooks or completion webhooks. They are still a single attempt
  (BEFLOW-27, W5-R2).
- **Delivery history fields.** `error` holds the failure reason (`HTTP 503`, the
  transport error, `Invalid webhook URL: ...`), `response_body` the first 1 KiB
  of the receiver's answer, and `status_code` is `null` instead of `0` when no
  response arrived (BEFLOW-24).
- **`failure_count` resets** when `PUT /outgoing-webhooks/{id}` turns a webhook
  on or changes its URL, so the first failed delivery after a fix no longer
  disables it again. A stored URL that the SSRF policy rejects is a failed
  delivery (no retries) and trips auto-disable, and a manual retry of it returns
  `200 {"success": false}` instead of `500` (BEFLOW-25).
- **`job.failed` also fires for sweep dead-lettering.** A job dead-lettered
  because its lease expired or its worker went offline now writes the
  `deadlettered` job-history row in the same statement and sends what a reported
  failure sends: the `job.failed` outgoing webhook (`data.status: "deadletter"`),
  the job's completion webhook and the realtime `JobStatusChange` and
  `JobFailed` events. It was the one silent failure path (BEFLOW-11, FEAT QW7).

### API keys and scopes

- **`prefix.*` queue patterns.** An entry `orders.*` covers every queue whose
  name starts with `orders.` (`orders.eu`, `orders.eu.west`), not `orders`
  itself or `ordersx`; `*` alone still means every queue and any other use of
  `*` is rejected (see Upgrade notes). One rule, `queue_scope_allows`, serves
  REST and gRPC, and a queue-scoped key can grant a pattern only under one of
  its own patterns that is at least as broad. The admin
  `POST /admin/organizations/{id}/api-keys` route validates `queues` like
  `POST /api-keys` (FEAT B2, QW6).
- **Row filters understand patterns.** Every queue-scope filter now calls the
  new SQL function `queue_in_key_scope(queue_name, scope)` instead of
  `queue_name = ANY(scope)`: REST settle and heartbeat, job, DLQ, workflow and
  schedule lists, dashboard and stats counts, workers lists (a worker is listed
  only when every queue it serves is in scope), gRPC settles, `GetJob`,
  `StreamJobs` and `ProcessJobs` claims, and the gRPC stream and realtime
  authorization. Without this a `prefix.*` key could enqueue and claim but not
  complete, and its jobs were hidden from every list (FEAT B2, QW6).
- **Pending billing email.** The verification code goes to
  `pending_billing_email` when one is set, and confirming it moves the address
  into `billing_email` as verified in one guarded statement. Sending the active
  address again withdraws the change, an organization without a verified address
  is still changed directly (unverified), and an admin write of `billing_email`
  counts as verified and clears a pending change. `GET` and `PUT
  /organizations/{id}` return `pending_billing_email`, and the signup hint
  `unverified_org_exists` also matches a pending address (W1-14).
- **Worker registration conflicts.** `POST /workers/register` (and gRPC
  `Register`) answer an id held by another organization, or by a worker of the
  same organization that serves a queue outside a queue-scoped key's scope,
  with one neutral `409`, and the scoped key can no longer move such a worker
  into its queues (BEJOB-19).

### Retention and performance

- **Claim index.** `idx_jobs_claim` (organization, queue, `priority DESC`,
  `created_at`; partial on `status IN ('pending', 'scheduled')`) has the claim
  query's predicate and order, so a claim reads the first rows of its queue
  instead of sorting its whole backlog: 252 ms became 0.4 ms at 300,000 pending
  jobs (PostgreSQL 16). The gRPC claim paths use the same predicate. The query
  is now the constant `queue::CLAIM_BATCH_SQL` and a test checks its plan
  (BEJOB-03).
- **Retention locks what it deletes.** The workflow, job and worker sweeps pick
  their rows `FOR UPDATE ... SKIP LOCKED`: the subselect re-checks status and
  age against the newest row version, and rows an open transaction holds are
  skipped. A plain `DELETE ... WHERE id IN (SELECT ...)` deleted a job that a
  retry had just moved back to `pending` (W5-R4).
- **Retention keeps a workflow's steps while the workflow exists.** A failed,
  dead-lettered or cancelled step of a workflow that still exists is kept,
  whatever the workflow's status: a deleted step took its dependency edges with
  it, so retrying the workflow ran the step's dependents ungated. Workflow
  retention runs first in the pass, so a purged workflow's steps go in the same
  pass (W5-R5).
- **`schedule_runs` is indexed.** `schedule_runs.job_id` (`ON DELETE SET NULL`)
  had no index, so every deleted job scanned all of `schedule_runs`: at 450,000
  runs and 2,000 dead-lettered jobs the first retention pass took 55 s inside the
  scheduler loop, which also fires cron schedules and recovers leases; now
  0.17 s. The `schedule_runs` sweep ranges over `(schedule_id, started_at)` per
  schedule and deletes by primary key: 84 ms became 50 ms, and 26 ms became
  0.7 ms with nothing to delete. Job retention statements delete 5,000 rows a
  pass (was 10,000) (W5-R6).
- **Scope filters keep their plans.** Migration `20261013130200` moves the
  pattern rewrite of `queue_in_key_scope()` into an `IMMUTABLE` helper, so a
  bound exact-name scope plans as `queue_name = ANY(...)` again and a prefix
  scope as a plain `LIKE ANY`; a scoped key's dashboard counts had dropped to a
  scan of the organization's whole job range (1.5 ms to 43 ms at 130,000 jobs).

### Migrations

All twelve run at startup, in this order:

- `20261013100000_job_claim_index.sql` (`CREATE INDEX CONCURRENTLY`
  `idx_jobs_claim`; a single statement outside a transaction)
- `20261013100001_job_claim_index_repair.sql` (rebuilds `idx_jobs_claim` if an
  interrupted concurrent build left it `INVALID`)
- `20261013100100_queue_config_checks.sql` (clamps stored `queue_config` rows
  into range, then adds the `max_retries` and `default_timeout` CHECKs)
- `20261013100200_job_lease_duration.sql` (adds nullable
  `jobs.lease_duration_secs`)
- `20261013100300_workflow_progress_cancelled_steps.sql` (redefines
  `update_workflow_progress()`: `failed`, else `cancelled`, else `completed`)
- `20261013130000_pending_billing_email.sql` (adds nullable
  `organizations.pending_billing_email`)
- `20261013130100_queue_in_key_scope.sql` (adds `queue_in_key_scope(text,
  text[])`)
- `20261013130200_queue_scope_patterns_fold.sql` (adds the `IMMUTABLE`
  `queue_scope_like_patterns(text[])` and redefines `queue_in_key_scope`)
- `20261013140000_schedule_runs_job_id_index.sql` (`CREATE INDEX CONCURRENTLY`
  `idx_schedule_runs_job_id`)
- `20261013140001_schedule_runs_job_id_index_repair.sql` (the `INVALID`-index
  repair for the previous one)
- `20261013140100_schedule_runs_retention_index.sql` (`CREATE INDEX
  CONCURRENTLY` `idx_schedule_runs_schedule_started`)
- `20261013140101_schedule_runs_retention_index_repair.sql` (the `INVALID`-index
  repair for the previous one)

The three `CREATE INDEX CONCURRENTLY` files carry no `SET lock_timeout`: sqlx
sends a `-- no-transaction` file as one query string, which Postgres runs as an
implicit transaction block that refuses `CREATE INDEX CONCURRENTLY`, so each is
a single statement. They need no lock that blocks reads or writes. With several
replicas starting together, a replica that waits on the migrator's advisory lock
can be chosen as the deadlock victim of the index build: startup then fails once
and the repair migration rebuilds the `INVALID` index on the next start, blocking
writes to that table for the build (under a second at 130,000 `jobs` rows).
Production is a single container. The other migrations start with
`SET LOCAL lock_timeout = '5s'` and change the catalog or define functions only,
apart from `20261013100100`, which first updates the few `queue_config` rows
(one per configured queue) that are out of range.

### Deferred / known

- **QW8 (event types).** `job.deadlettered`, `job.retried`, `workflow.completed`
  and `workflow.failed` are not subscribable yet. They need emit sites in the
  queue and scheduler code plus a CHECK-constraint migration and
  `VALID_WEBHOOK_EVENTS`; offering the names before anything emits them would be
  a silent wrong answer.
- **BEJOB-20 (P3, partly open).** The daily-cap part is fixed. The active-jobs
  cap is still check-then-insert, so concurrent `POST /jobs` can exceed it by a
  few; fixing it needs a per-organization lock or counter on the enqueue hot
  path (owner decision).
- **BEJOB-16 (P3, open).** Mixed clocks: the claim stamps lease expiry from the
  application clock while complete, fail and reclaim compare with the database
  `NOW()`, and the quota windows use `CURRENT_DATE` in the session time zone.
  Only the heartbeat renewal moved to the database clock (BEJOB-15). Keep
  replica clocks within a few seconds (the shortest lease is 5 s).
- **BEFLOW-05 (P2, open).** A dependency that disappears counts as satisfied:
  when a step of a workflow is deleted its dependency edges go with it, and the
  orphan sweep releases the gated dependents one hour later, so they can run
  without the step having run.
- **The expiry sweep still deletes workflow steps.** `expires_at` is accepted on
  a workflow job, and the sweep deletes expired `pending`, `scheduled`, `failed`
  and `deadletter` jobs without looking at their workflow. That is how BEFLOW-05
  is reached, and it also removes failed steps that retention now keeps while
  their workflow exists (W5-R5). Fix direction: cancel the dependents first, or
  skip workflow steps.
- **Realtime fan-out (BEFLOW-14, second half).** Each socket still holds its own
  Redis pub/sub connection (capped at 100 per organization). The queue stream
  statistics cache is per process, so N replicas run the aggregate at most N
  times per 4 s.
- **BEFLOW-21 (P3, partly open).** Only the overwrite of a finished workflow is
  fixed. Cancelling a workflow still sends no `job.cancelled` webhooks for the
  jobs it cancels and does not stop jobs that are already `processing`.
- **BEJOB-19 (P3, partly open).** Worker ids are still one global namespace (a
  per-organization namespace is deferred), and a queue's `active_workers` counts
  `status = 'healthy'` with no heartbeat recency. Offline rows are now purged.
- **W5-R1 (P3, design note).** `POST /jobs/{id}/retry` and `POST /jobs/dlq/retry`
  by a queue-scoped key re-open sweep-cancelled dependents in queues outside the
  key's scope and revive the failed workflow, taking a workflow slot. Reviewed
  and left as is: the key could already cause the opposite cascade by failing or
  cancelling the step, the dependents come back gated and unchanged, and nothing
  of them is returned to the key. An operator who wants a cancelled dependent to
  stay cancelled cannot pin it, short of cancelling the workflow.
- **W5-R3, single-job retry (by design).** `POST /jobs/{id}/retry` still refuses
  a step whose failed workflow does not fit under `max_workflows`; skipping the
  charge would reopen the W4-01 cap bypass.
- Queue `rate_limit` is still stored and returned, not enforced (BEBILL-11,
  BEJOB-12; see 0.1.120).

---

## [0.1.120] - 2026-10-11

Fixes from the 2026-10-10 bug hunt (wave 4): Stripe checkout trust, plan limits,
client-IP handling and the email-login throttles.

### Upgrade notes

- **Stripe: send two more events to the billing webhook.** In the Stripe
  dashboard, the `/api/v1/billing/webhook` endpoint must also send
  `checkout.session.async_payment_succeeded` and
  `checkout.session.async_payment_failed` (next to the six it has). Until then a
  checkout paid by a delayed method (SEPA, ACH) is never linked to its
  organization (BEBILL-15).
- **Payment Link checkouts are no longer trusted.** A completed checkout is
  trusted only when it carries the organization in its metadata, which only the
  new `POST /api/v1/billing/checkout` sets. A legacy Payment Link checkout (the
  organization named by `client_reference_id`, a URL parameter anyone can edit)
  now links only an organization that has no live subscription and whose
  verified billing email the payer used at checkout, and it never cancels
  anything. Any other legacy checkout is acknowledged and not linked, so the
  customer pays and stays on the old plan until you link them by hand. Watch the
  logs for `Not linking a Payment Link checkout` (organization id, customer id,
  subscription id, event id). An upgrade through a Payment Link no longer
  cancels the old subscription either: cancel it in Stripe or the billing portal
  (BEBILL-02).
- **The website and the dashboard must switch to `POST /api/v1/billing/checkout`**
  (body `{"plan": "starter" | "pro"}`, redirect to the returned `url`) together
  with, or right after, this release. Deactivate the public Payment Links in
  Stripe once nothing uses them.
- **`TURNSTILE_SECRET_KEY` stays unset** until both the marketing site and the
  dashboard render the Turnstile widget and send `turnstile_token` to
  `POST /auth/email/start`. Once it is set, a start request without a valid
  token is `400 CAPTCHA_FAILED` (BEAUTH-11, FESF-15).
- **Client IPs: edge headers count only from a private peer.** Without
  `TRUSTED_CLIENT_IP_HEADER`, `CF-Connecting-IP` and `X-Real-IP` are believed
  only when the TCP peer is a loopback, private, link-local or unique-local
  address (a proxy on the same host or network, like production's cloudflared);
  any other caller is rate-limited by its own address. Production needs no
  change and logs one warning at boot while the header is unset. A self-hosted
  proxy that reaches the backend from a public address must set
  `TRUSTED_CLIENT_IP_HEADER`, or every caller shares that proxy's one bucket
  (BEAUTH-10).
- **Throttled `POST /auth/email/verify` answers 429**, with `Retry-After`, not
  401. A client that matched on 401 for "too many attempts" must handle 429
  (BEAUTH-06).
- **`-1` in a `custom_limits` resource cap now means unlimited** (the eight
  caps `max_jobs_per_day` to `max_webhooks`; it used to be ignored, which meant
  the plan default), as `null` does and as `-1` does in the `SPOOLED_PLAN_*`
  variables. The admin API now rejects invalid `custom_limits`
  (see Limits). Run the checks in `docs/guides/deployment.md`, "0.1.120 checks",
  after the rollout (BEBILL-07, BEBILL-26).
- **Admin soft delete now also pauses the organization's schedules, disables its
  outgoing webhooks and removes its incoming-webhook token**, and restoring
  `plan_tier` does not turn any of them back on. Organizations soft-deleted
  before this release keep their active schedules and enabled webhooks in the
  database until you stop them (SQL in the same guide) (BEFLOW-06, BEAUTH-15).
- **`max_workflows` counts pending and running workflows only**, so finished runs
  no longer hold a slot (operator decision). Plan numbers are unchanged
  (BEBILL-10, BEFLOW-17).
- **`GET /billing/status` needs an unrestricted API key** (queue-scoped keys get
  403), like the billing portal (BEBILL-23).
- `FRONTEND_URL` is optional: it is the website base URL Stripe Checkout returns
  to (`<FRONTEND_URL>/account/billing?checkout=success|cancel`), default
  `https://spooled.cloud`. `docker-compose.prod.yml` forwards it, and
  `TURNSTILE_SECRET_KEY`.
- Three new migrations run at startup (listed below). All three are quick: a
  column with a constant default, function definitions, and one small `UPDATE`
  of `api_keys`. During a rolling deploy an old pod's email login can still
  insert an `Email Login` key that is not marked as a system key; the backfill
  in the guide fixes it and is safe to re-run.

### Billing

- **Server-side checkout.** `POST /api/v1/billing/checkout` creates a Stripe
  Checkout Session bound to the authenticated organization: the session and its
  subscription carry `metadata.spooled_org_id`, and `client_reference_id` is
  set too. It reuses the organization's Stripe customer, otherwise Checkout is
  prefilled with the verified billing email. Needs an unrestricted key. `400`
  when `plan` is not `starter` or `pro`, `409` when the organization already has
  that plan with an active or trialing subscription (use the billing portal),
  `503` when Stripe, the plan's price id or the Stripe call is unavailable
  (BEBILL-02, BE-08).
- **Completed checkouts are trusted through metadata only.** Before, anyone who
  knew an organization id could open a Payment Link with that id, pay for a
  plan, take over that organization's billing and have its real subscription
  cancelled. Legacy Payment Link checkouts follow the rule in the upgrade notes
  (BEBILL-02).
- **A replaced subscription is cancelled reliably.** When a server-created
  checkout replaces a live subscription, the old id is recorded in
  `organizations.stripe_superseded_subscription_ids` by the same statement that
  relinks the organization, and removed only after Stripe confirms the cancel
  (a 2xx, a 404, or a rejected cancel of a subscription that has already ended).
  A failed cancel makes the webhook answer 5xx so Stripe redelivers the event,
  instead of leaving the customer billed twice. The cancel pass also runs when
  the relink itself was skipped as stale, and never cancels the organization's
  current subscription. All Stripe API calls now time out after 10 s (5 s to
  connect); the cancel used to wait 20 s and the others did not time out
  (BEBILL-14).
- **A second subscription of the same Stripe customer no longer takes over the
  organization.** Checkout now reuses the customer, so
  `customer.subscription.created` for the new subscription could arrive before
  `checkout.session.completed` and hide the old one, which was then never
  cancelled. `customer.subscription.created/updated` for a different
  subscription are ignored while the organization's current one is live; the
  completed checkout moves the organization over (BEBILL-14).
- **Delayed payments are linked.** `checkout.session.async_payment_succeeded`
  links the organization like `checkout.session.completed` does;
  `checkout.session.completed` with `payment_status=unpaid` stays an
  acknowledged no-op (the money arrives as its own event); and
  `checkout.session.async_payment_failed` is logged at warn level and links
  nothing (BEBILL-15).
- **Events that arrive before the checkout link answer 409, not 500.**
  `customer.subscription.created/updated`, `invoice.paid` and
  `invoice.payment_failed` for a customer that is not linked yet (and younger
  than 24 h) are logged at info level and answered `409 CONFLICT`; Stripe retries
  any non-2xx exactly as before. This was an error-level log and a 500 on every
  new subscription (BEBILL-25).
- `GET /billing/status` requires an unrestricted key (BEBILL-23).

### Limits

- **The email-login key is a system key.** `api_keys.is_system` marks keys
  Spooled creates itself; today that is only the `Email Login` key behind
  dashboard sessions. System keys are excluded from `max_api_keys` (a Free
  organization's second key slot is no longer used up by its first email
  login), are shown as `is_system: true` in `GET /api-keys`,
  `GET /api-keys/{id}` and the `PUT` response, and are found by the flag rather
  than by name. No request can set the flag (BEAUTH-08, BEBILL-09).
- **`max_workflows` counts only pending and running workflows** (BEBILL-10,
  BEFLOW-17). Retrying a failed workflow turns it back into a running one, so
  `POST /workflows/{id}/retry` now takes the workflows lock and pays the cap
  first: `429 QUOTA_EXCEEDED` at the cap, `403 feature_disabled` on a plan
  without workflows (W4-01).
- **Re-activating through `PUT` pays the cap.** `PUT /api-keys/{id}` and
  `PUT /schedules/{id}` with `is_active: true` check the plan cap the way create
  and `/resume` do (`429 QUOTA_EXCEEDED`), under the per-organization lock and
  against the row's current state, so two concurrent re-activations of one row
  are charged once and turning a row off never fails on quota. A re-activated
  schedule's next run is computed from now instead of firing the run it missed
  while paused (BEAUTH-09, BEBILL-06, BEFLOW-07).
- **`custom_limits` is validated.** `PATCH /admin/organizations/{id}` answers
  `400 VALIDATION_ERROR`, listing every problem at once, for a value that is not
  an object, an unknown key, a non-integer, a negative number (except `-1` on a
  resource cap) or an out-of-range number; `null` and `{}` still reset. Retention
  overrides are limited to 0..=36500 days. One table, `OVERRIDE_KEYS` in
  `src/config/plans.rs`, drives both the validation and the runtime reading
  (BEBILL-07, BEBILL-26).
- **A bad stored retention override can no longer stop retention.** The sweep
  cast `custom_limits` to an integer in SQL, so one organization with a string,
  a fraction or an out-of-range number made the retention statements fail for
  every organization, and a stored `-1` deleted all of that organization's
  completed jobs. The sweep now reads overrides through
  `custom_retention_days()`, which returns the plan default for anything that is
  not a whole number of days (BEBILL-07).
- **Admin soft delete stops everything that acts for the organization**, in one
  transaction: keys revoked, schedules paused, outgoing webhooks disabled, the
  incoming-webhook token removed, `plan_tier = 'deleted'`. The cron due-query
  skips deleted organizations, and `POST /webhooks/{org_id}/custom` answers 404
  for one, like for an unknown organization (BEFLOW-06, BEAUTH-15).
- **Documentation:** an API key's `rate_limit` is requests per minute, checked
  after the organization's plan limit, so it can only lower that limit
  (BEBILL-12); a queue's `rate_limit` is stored and returned but not enforced
  (see Deferred / known).

### Auth and rate limits

- **Client IP comes from the TCP peer.** The server now serves with the peer
  address, and every limiter resolves the client the same way: the configured
  `TRUSTED_CLIENT_IP_HEADER` from any peer; otherwise `CF-Connecting-IP` /
  `X-Real-IP` only from a private peer; then `X-Forwarded-For` counted from the
  right past `TRUSTED_PROXY_HOPS`; then the peer itself. This covers the public
  and admin limiters, the failed-auth budget (REST middleware and
  `/auth/login`), `check-email`, `check-slug`, and email-login start and verify.
  A missing configured header falls back to the peer instead of one shared
  `unknown` bucket. Before, a client that reached the backend directly could
  choose its own bucket with `CF-Connecting-IP`. The old two-argument
  `client_ip` helper is removed (BEAUTH-10).
- **An IPv6 /64 is one client.** Rate-limit ids reduce an IPv6 address to its /64
  (an IPv4-mapped address to plain IPv4), so rotating addresses inside a /64 no
  longer gives fresh buckets. Existing IPv6 counters reset at deploy
  (BEBILL-24).
- **A stranger's wrong guesses no longer lock the owner out of email login.**
  The strict verify budget is 5 guesses per 10 minutes per (address, client IP);
  a per-address ceiling of 20 per 10 minutes only makes callers wait for the
  window to end. While these Redis budgets are enforced, a login code tolerates 40
  attempts, so guessing within the budgets never invalidates the owner's code
  (without Redis the old per-code cap of 5 applies). Over a budget,
  `POST /auth/email/verify` answers `429 RATE_LIMIT_EXCEEDED` with `Retry-After`
  and a message naming the wait. The price: a guesser spread over more than four
  client addresses can make about 200 code comparisons per address per hour (it
  was about 75) out of 10^6 codes (BEAUTH-06).
- **`POST /auth/email/start` is throttled per client IP** (3 per minute and 10
  per hour; `429` with `Retry-After`; it fails open on a Redis error unless
  `RATE_LIMIT_FAIL_CLOSED` is set) and accepts an optional `turnstile_token`,
  checked with Cloudflare Turnstile when `TURNSTILE_SECRET_KEY` is set (`400
  CAPTCHA_FAILED` when it is missing, rejected or cannot be verified; it fails
  closed). A code the mail provider failed to send no longer uses up the
  address's 5 codes per hour: the row is written after a successful send, for
  login codes and for billing-email confirmation codes (BEAUTH-11, FESF-15).
- **A login code works once, even when verified twice at the same moment.** The
  code is consumed with `used_at IS NULL` and the row count checked, so parallel
  verifies of one code create one session or one signup token (BEAUTH-24).

### Migrations

- `20261012100000_stripe_superseded_subscriptions.sql` (adds
  `organizations.stripe_superseded_subscription_ids`)
- `20261012110000_system_api_keys_and_active_workflow_count.sql` (adds
  `api_keys.is_system` with a backfill of the `Email Login` keys, and redefines
  `get_org_resource_counts` on top of the draining-workers definition)
- `20261012110100_tolerant_retention_overrides.sql` (adds
  `custom_retention_days(jsonb, text)`)

### Deferred / known

- **Queue `rate_limit` is stored, not enforced** (BEBILL-11, BEJOB-12; operator
  decision). `PUT /queues/{name}/config` still accepts, validates, stores and
  returns it, but no claim path enforces it, and enforcement is not built
  (F02). The OpenAPI text and the doc comments now say so.
- **W4-02 (P3, open).** Two server checkouts paid in two browser tabs: the older
  event is skipped as stale, so its subscription stays billing and is never
  linked. Needs an owner decision, because the obvious fix cancels a
  subscription the customer has paid for.
- **W4-03 (P3, open).** Writing the code row only after the mail is sent widens
  the check-then-insert race on the 5 codes per hour cap: concurrent starts for
  one address can send more than 5 codes.
- **W4-04 (P3, open).** The per-address verify ceiling (20 per 10 minutes) can
  still be burnt by one guesser who rotates through the /64s of an IPv6 /56; the
  owner then waits out the window, and no code is invalidated.
- **W4-05 (P3, open).** No peer-aware regression test covers `/auth/login` and
  the REST failed-auth budget (the peer-aware tests cover the public limiter,
  `check-slug` and email start).
- Known billing limits: a checkout for a different plan cancels the previous
  subscription at once and without proration (the portal is the fairer way to
  change plans); invoice events are not scoped to the organization's current
  subscription, so `invoice.payment_failed` for a replaced subscription of the
  same customer can mark the organization `past_due` (paid entitlements stay);
  deleting an organization does not cancel a superseded subscription whose
  cancel is still pending; a subscription someone creates by hand in the Stripe
  dashboard for an already linked customer is ignored while the organization's
  current one is live, so switch the organization over through checkout or the
  admin API.

---

## [0.1.119] - 2026-10-11

Fixes from the 2026-10-10 bug hunt (wave 3): the gRPC API, authentication cost,
process supervision and the production configuration.

### Upgrade notes

- **Omitted gRPC leases stay 300 s, now configurable.** `Dequeue`,
  `StreamJobs`, `ProcessJobs` and `RenewLease` without a lease (proto3 `0`) get
  `GRPC_DEFAULT_LEASE_DURATION_SECS`, default 300 as before this release (`0` or
  blank also means 300, a value above 3600 is lowered to 3600, and one at or
  below `WORKER_HEARTBEAT_INTERVAL_SECS` or below 5 stops the server at startup:
  such a lease would expire between heartbeats). It is separate from `WORKER_LEASE_DURATION_SECS` (the
  REST default, 30 s on the hosted service) because the Go SDK's `StreamJobs`
  cannot send a lease and the Go and PHP `Dequeue` / `RenewLease` send none
  unless set: on 30 s their longer jobs would be handed to a second worker. An
  explicit lease is honoured as before. `Register` reports this lease as
  `lease_duration_secs`; `heartbeat_interval_secs` is
  `WORKER_HEARTBEAT_INTERVAL_SECS`.
- **`StreamJobs` holds one job per stream.** The next job is claimed only once
  the delivered one is settled (completed or failed), released, or its lease
  has run out. Run one stream per concurrent job slot (up to 100 per
  organization per server), or use `Dequeue` / `ProcessJobs`, if a worker ran
  several jobs from one stream at once.
- **Production refuses `EMAIL_PROVIDER=console`.** `docker-compose.prod.yml`
  still defaults to it, so set `EMAIL_PROVIDER` (and its API key) before
  deploying, or the container exits at startup. An unset or unknown `RUST_ENV`
  counts as production, so a local run needs `RUST_ENV=development`.
- **`GET /health` is 503 while the database is down**, so `curl -f`
  healthchecks and the container `HEALTHCHECK` now fail in that case.
- The new migration `20261011150300_count_draining_workers.sql` runs at startup
  and changes the worker count (see "Draining workers" below).

### gRPC

- **The default gRPC lease is configurable.** An omitted (or `<= 0`) lease on
  `Dequeue`, `StreamJobs`, `ProcessJobs` and `RenewLease` is
  `GRPC_DEFAULT_LEASE_DURATION_SECS` (default 300, the previous fixed value;
  `0` means unset, at most 3600 s, and a value at or below
  `WORKER_HEARTBEAT_INTERVAL_SECS` or below 5 fails startup, so a worker that
  sends no lease never gets one shorter than its heartbeat). It does not follow the REST `WORKER_LEASE_DURATION_SECS`,
  so clients that cannot send a lease keep the lease they have always had.
  `Register` returns that lease and `WORKER_HEARTBEAT_INTERVAL_SECS` instead of a
  fixed 300/10 (BEGRPC-10, W3R-03).
- **Workers can re-register under a stable id.** `RegisterWorkerRequest` has an
  optional `worker_id` (field 7). Send the same id after a restart and the
  server updates that worker instead of adding one, so a restarting worker at the
  plan's `max_workers` is no longer locked out. Ids follow the REST rules, are
  scoped to the organization, and an id another organization uses is
  `ALREADY_EXISTS`. Wire-compatible; SDKs need regenerated stubs to send it
  (BEGRPC-08).
- **`Register` enforces `max_workers` atomically**, under the same advisory lock
  and transaction as REST, so concurrent registrations can no longer overshoot
  the cap (BEGRPC-07).
- **Draining workers count toward `max_workers`** on REST and gRPC, and in
  `GET /organizations/usage`, for as long as they keep heartbeating. A worker
  that heartbeated `draining` used to drop out of the count and let an
  organization run any number of workers. One silent for 2 minutes now goes
  offline like any other stale worker and frees its slot (BEGRPC-15).
- **`Enqueue` validates like REST.** Queue name up to 100 characters, priority
  -100..100, idempotency key up to 255 characters, tags up to 64 KB of JSON, and a
  `scheduled_at` outside years 1-9999 are `INVALID_ARGUMENT`; database CHECK and
  row-size errors are `INVALID_ARGUMENT` instead of `INTERNAL`. An all-zero
  `scheduled_at` means unset (it used to store 1970). `Register` and `Heartbeat`
  apply the REST limits too (metadata 64 KB, `worker_type` and `version` 50
  characters, worker id rules); `max_concurrency` above 100 is lowered to 100
  (BEGRPC-09, BEGRPC-21).
- **Whole numbers in payloads and results stay integers.** `42` round-trips as
  `42`, not `42.0`, for values below 2^53 (BEGRPC-05).
- **Settling a finished job is `FAILED_PRECONDITION`.** `Complete`, `Fail` or
  `RenewLease` on a job that already finished returns the message
  `Job is already <status>` (`CONFLICT` inside `ProcessJobs`), like REST's 409,
  not `NOT_FOUND` (BEGRPC-17).
- **`StreamJobs` claims on demand and is capped.** A stream keeps one job with
  the worker: it claims the next job only once the previous one is settled
  (completed or failed), released, or its lease has run out, so one stream runs
  one job at a time and a worker opens one stream per concurrent job slot. Before, it claimed whenever the client's
  HTTP/2 window had room, so a worker holding one job was leased as many further
  jobs as that window held (about 64 KB of them for grpc-go), which expired
  unread and used up their retries. A job
  claimed but not yet handed over when the client disconnects goes back to
  pending without using a retry. At most 100 streams per organization per server
  (`RESOURCE_EXHAUSTED` beyond that). The rate limit is charged when a stream
  opens and per delivered job, not per idle poll, and a stream over its limit
  waits instead of ending. A change to a key's rate limit applies to open
  `StreamJobs` and `ProcessJobs` streams. A claim reads the organization's plan
  limits from the key row it already holds, so it never waits for a second
  database connection; with the cached limits gone (TTL expiry or a Redis outage)
  and as many busy streams as pool connections, that wait used to stall the
  whole process (BEGRPC-03, BEGRPC-12, BEGRPC-22, W3R-01, W3R-02).
- **Responses stay under the 4 MiB message limit.** A `Dequeue` batch stops at
  about 3 MiB (always at least one job) and the rest stay pending; a job too large
  for any message is dead-lettered with the reason instead of blocking the queue.
  A claim error part-way through a `Dequeue` batch returns the jobs already
  claimed instead of failing the call and leaving them leased (BEGRPC-04,
  BEGRPC-24).
- Dead-lettering over gRPC no longer counts an extra retry (`retry_count` and the
  DLQ `total_retries` match REST). The `job.created` webhook for gRPC jobs
  carries the real initial status (`scheduled` for a future `scheduled_at`) and
  the priority. `ProcessJobs` ends with the request stream's error (for example
  an oversized message) instead of a clean OK (BEGRPC-16, BEGRPC-18, BEGRPC-23).
- Worker RPCs: `Heartbeat` without metadata keeps the stored metadata, and with an
  empty status keeps the current status without a warning (an offline worker
  still comes back as healthy); repeated `Deregister` no longer drives the
  `workers_active` gauge negative. Worker RPCs follow `RATE_LIMIT_FAIL_CLOSED`
  like the queue RPCs (a Redis error no longer fails them with `INTERNAL` in the
  default fail-open mode). gRPC health follows database reachability (checked
  every 10 s) instead of always reporting SERVING (BEGRPC-06, BEGRPC-11,
  BEGRPC-25).

### Authentication

- **bcrypt no longer runs on the async runtime.** Every API-key verification
  (REST, `/auth/login`, gRPC) runs on the blocking pool behind one process-wide
  limit (half the cores, 1-4), and legacy-key scans run one at a time, so a burst
  of bad keys cannot stall requests, the scheduler or the health probes
  (BEOPS-04).
- **Legacy keys are not refused while a scan is busy.** REST (with `/auth/login`)
  and gRPC scan legacy keys on separate turns, so unknown keys on one transport
  never delay legacy keys on the other. Concurrent requests for the same key share
  one scan. A request waits for its turn about as long as a scan takes (measured
  on the host, plus 1 s, at most 10 s), then re-checks whether the scan it waited
  for already found its key. If the turn is still busy the answer is
  `503 SERVICE_UNAVAILABLE` with `Retry-After: 5` (gRPC `UNAVAILABLE`), never 401,
  and the key is not remembered as unknown. Before, a request waited a flat 2 s,
  less than one scan of ten keys at bcrypt cost 12, so concurrent requests for a
  dormant legacy key got 401s that SDKs do not retry (W3R-06, W3R-07, W3R-08).
- **REST, login and gRPC share one key path and one cache.** The Redis record
  cache, then a negative cache (an unknown key is refused for 60 s without
  touching the database), then the indexed `lookup_hash`, then the bounded
  legacy scan. A repeat gRPC call skips bcrypt, a REST revoke ends the gRPC key
  too, and `last_used` is written at most once per 5 minutes instead of on every
  RPC (BEGRPC-01, BEGRPC-25).
- **A per-IP failed-auth budget (20 per minute)** skips only the legacy
  `lookup_hash IS NULL` scan for an address that keeps sending unknown keys. Keys
  that match by `lookup_hash` always authenticate. Legacy keys stay supported and
  nothing is rotated or deactivated (operator decision). gRPC cannot be budgeted
  per address (the peer address it sees is the ingress), so all gRPC callers
  share one budget of 60 failures per minute (Redis key `auth_fail_grpc`) with
  the same effect: over it, gRPC skips the legacy scan (401, not negatively
  cached) until the minute is up. A budget is charged before the scan, so
  concurrent requests and requests the client cancels count too, and the charge
  is taken back when the scan finds the key or never runs. A Redis error leaves
  both budgets open (BEAUTH-05, BEGRPC-13, W3R-06, W3R-08).
- **`/auth/login` resolves keys exactly like the middleware**, so it refuses keys
  of soft-deleted organizations (401) instead of issuing tokens that every later
  JWT check rejected. A key it could not check is a 503 with `Retry-After`, not a
  500.
- **A database failure during authentication no longer leaks database text.** The
  status is `503 SERVICE_UNAVAILABLE` "Authentication is temporarily unavailable"
  (with `Retry-After: 5`) when the database cannot be reached, otherwise `500`
  "Authentication failed";
  gRPC returns `UNAVAILABLE`. It used to be a 500 with the raw sqlx message, or
  "API key is inactive". `GET /schedules/{id}/history` no longer returns database
  error text either (BEOPS-27).

### Runtime and operations

- **The process exits when a part of it dies.** It exits non-zero, so the
  container restart policy brings it back, when the gRPC port is busy or the TLS
  certificate or key is bad, or when the gRPC server, the scheduler or the metrics
  server stops. Before, the process kept running and reported healthy
  (BEGRPC-14, BEOPS-09).
- **Graceful shutdown covers gRPC.** Health turns `NOT_SERVING` first, then
  in-flight calls finish (up to 10 s) while HTTP drains. The whole shutdown, open
  SSE streams included, is bounded by the 30 s shutdown timeout, so the process
  still releases its jobs and closes the database pool (BEOPS-24).
- **`GET /health`** returns 503 with the same body when the database is down (a
  Redis outage stays 200 with `cache: false`, `status: degraded`). The body adds
  `grpc` and `scheduler` booleans; either being false makes `status` degraded
  (BEOPS-21, BEOPS-09).
- **Redis half-open connections are detected.** Every Redis call and the health
  check are capped at 500 ms, including any wait for a reconnect; three timeouts in
  a row (or a failed health ping) replace the connection, at most once per second,
  and Redis sockets use TCP keepalive. A stalled Redis used to hold requests for
  seconds (W1-02).
- **A Redis that is down at startup is picked up when it comes back.** With
  `REDIS_URL` set or `RATE_LIMIT_FAIL_CLOSED` on, the process keeps a
  reconnecting client and runs degraded (`/health`: `cache: false`,
  `status: degraded`) until Redis answers. Before, it ran without Redis until
  restarted: under `RATE_LIMIT_FAIL_CLOSED` every request was refused while
  `/health` reported healthy. Without `REDIS_URL` and fail-closed, a missing Redis
  is still optional (W3R-04).
- **Prometheus metrics are wired up.** `spooled_api_requests_total` and
  `spooled_api_request_duration_seconds` (method, route template, status class),
  `spooled_database_connections_active` and the new
  `spooled_database_connections_max` are recorded; REST failures count
  `spooled_jobs_failed_total` and `spooled_jobs_deadlettered_total`; REST and gRPC
  completions observe `spooled_job_duration_seconds`. `spooled_redis_operations_total`
  and its two alerts are gone (nothing fed them); the latency and database-pool
  alerts and the Grafana panels are corrected. The metrics server returns an error
  instead of panicking when it cannot bind (BEOPS-07).
- `POST /workflows` no longer takes a second database connection while its
  transaction holds the organization lock, so concurrent creates cannot exhaust
  the pool (BEOPS-10).
- **Rolling back to an older image no longer crash-loops** on migrations a newer
  release already applied: unknown applied migrations are ignored, and the
  checksums of the known ones are still checked (BEOPS-08).
- Dashboard `uptime_seconds` and `started_at` count from process start, not from
  the first dashboard request (BEOPS-22).
- `POST /jobs/bulk` accepts bodies up to 100 jobs at the largest plan payload cap,
  capped at 32 MiB (was axum's 2 MiB default, so 100 jobs of 25 KB were refused);
  other routes keep 2 MiB (BEOPS-16).
- Postgres (`sslmode=require` / `verify-*`) and Redis (`rediss://`) connections can
  use TLS, through rustls with the ring provider. Plain URLs behave as before. The
  bundled web PKI roots cover public CAs; a private CA may need a different root
  setup (BEOPS-14).

### Configuration and deployment

- **`docker-compose.prod.yml` forwards the settings the app reads:**
  `RATE_LIMIT_FAIL_CLOSED`, `CORS_ALLOWED_ORIGINS`, `EXTERNAL_URL`, `ENABLE_HSTS`,
  `TRUSTED_CLIENT_IP_HEADER`, `TRUSTED_PROXY_HOPS`, `OUTGOING_WEBHOOK_MAX_ATTEMPTS`,
  `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES`, `DATABASE_TEST_BEFORE_ACQUIRE`,
  `DATABASE_DIRECT_URL`, `GRPC_PORT` and the new
  `GRPC_DEFAULT_LEASE_DURATION_SECS` (default 300). A blank value counts as unset for every
  numeric and flag setting (and keeps the default CORS origins), so
  `${NAME:-}` forwarding changes nothing until you set it. Before, setting
  `RATE_LIMIT_FAIL_CLOSED` or `CORS_ALLOWED_ORIGINS` in the stack had no effect
  (BEOPS-13).
- The backend container gets `stop_grace_period: 40s` (the Docker default of 10 s
  would SIGKILL the shutdown drain), and the Kubernetes base deployment
  `terminationGracePeriodSeconds: 40` (was 30): the 30 s shutdown bound plus
  releasing jobs and closing the pool.
- **The bundled Prometheus works with `METRICS_TOKEN`.** It sends the token as a
  bearer credential and loads `docker/prometheus/spooled-rules.yml`. Before, a
  non-empty token made every scrape a 401 and no alert rules were loaded (a single
  downloaded compose file has no rules directory, which means no rules, not an
  error) (BEOPS-06).
- **Production refuses `EMAIL_PROVIDER=console`** (the default when the variable
  is unset or misspelled): login codes would only be written to the log, the API
  would still answer 200, and anyone with log access could sign in as any user.
  Development and staging are unaffected (BEOPS-17).
- Migrations run over `DATABASE_DIRECT_URL` when it is set, bypassing PgBouncer
  (the migrator's session-level lock is not reliable in transaction mode). The build
  re-runs when `migrations/` changes, so a new `.sql` file alone is embedded
  (BEOPS-19, BEOPS-32).
- The Kubernetes ingress no longer pins clients to one pod with
  `upstream-hash-by: $request_uri` (BEOPS-18).
- Migration convention for new migrations: start with `SET LOCAL lock_timeout =
  '5s'` and add foreign keys `NOT VALID`, then `VALIDATE CONSTRAINT` separately
  (W1-10). Documented in `docs/guides/deployment.md`.

### Migrations

- `20261011150300_count_draining_workers.sql` (adds
  `worker_counts_toward_cap(status, last_heartbeat)` and redefines
  `get_org_resource_counts` to use it)

### Deferred

- Requiring the claiming `worker_id` to be a live registered worker of the
  organization on claim and dequeue (BEGRPC-15, owner decision: breaking for REST
  and gRPC consumers that never call Register).
- Pending billing email, so a typo does not drop email login until the new
  address is confirmed (W1-14, moved to a later wave).

---

## [0.1.118] - 2026-10-10

Worker-semantics fixes from the 2026-10-10 bug hunt (wave 2).

### Fixed

- **The stale-worker sweep no longer re-runs jobs that are still running.** It
  released (or dead-lettered) every `processing` job of a worker that missed
  worker heartbeats for two minutes, even when the job's lease was live and
  being renewed. A worker busy in one long job (the PHP SDK sent no worker
  heartbeat while a handler ran) therefore had the job handed to someone else
  mid-run. Jobs with an unexpired lease are left alone; expired leases are
  recovered as before. A successful job heartbeat now also refreshes the
  worker's `last_heartbeat`.
- **`POST /jobs/{id}/fail` records any failure text.** An empty or over-long
  `error` was a 400, and SDK workers that forwarded an exception message
  unmodified left the job `processing` until its lease expired. Empty text is
  stored as "Job failed"; text over 4096 bytes is truncated (same rule as gRPC).
- **gRPC `Fail` without `retry` honours `max_retries`.** `FailRequest.retry` is
  now `optional`: omitted means retry like REST, only an explicit `false`
  dead-letters at once. Before, every client that did not set the field
  dead-lettered jobs on their first failure. Wire-compatible: existing clients
  that never set `retry` get the REST behaviour without upgrading.

---

## [0.1.117] - 2026-10-10

Fixes from the 2026-10-10 code-level bug hunt (wave 1).

### Fixed

- **Schedules no longer go silent for most of a day at the DST fall-back.** In
  the repeated hour, the cron stepper mistook its "already fired" guard for a
  date mismatch and jumped to the next midnight, so every hourly or `*/N`-minute
  schedule in a DST timezone stopped for about 20 hours (Europe on 2026-10-25,
  the US on 2026-11-01). In the repeated hour, a schedule whose minute is `*` or
  `*/N`, or whose hour is `*`, keeps its real-time cadence; every other schedule
  (`30 1 * * *`, `0 */2 * * *`) still fires once. A spring-forward day no longer
  makes 00:00–00:59 schedules skip the next day.
- **Redis reconnects by itself.** The cache held one `MultiplexedConnection`
  that stayed broken after any Redis restart, leaving rate limiting, logout and
  session revocation, the auth cache and email-attempt budgets dead until the
  API restarted. It now uses a `ConnectionManager` with short reconnect
  attempts (callers fall back to their fail-open / fail-closed path within a
  couple of seconds), and a failed health-check PING replaces the connection so
  a half-open socket cannot stick. `/health` reports `degraded` while a
  configured Redis does not answer, and the startup log no longer prints the
  password embedded in `REDIS_URL`.
- **Deleting a parent job no longer deletes its children.** `jobs.parent_job_id`
  was `ON DELETE CASCADE`, so retention, expiry and DLQ purges of a parent
  silently deleted child jobs in any status. It is `ON DELETE SET NULL` now, and
  indexed, so retention no longer scans the whole table per deleted row. A job
  still blocked on a dependency (parent or workflow edge) that is deleted
  before it completed is cancelled by a database trigger, whatever deleted it
  (expiry, queue delete, DLQ purge); before, it was either deleted with the
  parent or released to run an hour later. The expiry sweep cancels those
  children first so it can send `job.cancelled` (reason `parent_expired`).
- **Email login only trusts a verified billing email.** Any key holder could set
  `billing_email` to someone else's address; when that person later signed up
  by email, they were logged into the squatter's organization. Organizations
  now carry `billing_email_verified_at`; changing the address clears it, and
  email login, signup and the uniqueness check only consider verified
  addresses. Addresses are stored lower-cased. New routes confirm an address:
  `POST /api/v1/organizations/billing-email/verification` sends a code and
  `POST /api/v1/organizations/billing-email/verify` checks it (a wrong or
  expired code is a 400). When an email-login code is verified for an address
  that an unconfirmed org holds, the signup response carries
  `unverified_org_exists: true` so clients can point the owner at the
  confirmation step instead of a second signup. Existing addresses that email
  login could already resolve (stored lower-cased; the oldest of duplicates)
  are grandfathered as verified; any admin write of `billing_email` counts as
  verified.
- **Empty secrets no longer count as configured.** `ADMIN_API_KEY`,
  `STRIPE_BILLING_WEBHOOK_SECRET`, `STRIPE_SECRET_KEY`, `METRICS_TOKEN`,
  `EMAIL_API_KEY`, the SMTP settings and `EXTERNAL_URL` arriving as empty
  strings (the compose `${NAME:-}` default) used to be treated as set: an empty
  admin key opened closed registration to an empty `X-Admin-Key` header, and an
  empty webhook secret let forged billing webhooks verify.
- **Deleting an organization cancels its Stripe subscription** (self-serve and
  admin, soft and hard delete). If the cancel fails, nothing is deleted. The
  Stripe call has a 20 s timeout, and the subscription is recorded as canceled
  so a later hard delete does not cancel it twice. Stripe events no longer
  overwrite a soft-deleted organization's `plan_tier` tombstone.
- **DLQ retry and purge accept `queue` as well as `queue_name`.** Unknown fields
  are ignored, so a purge that said `queue` (as the PHP docs did) deleted
  dead-lettered jobs of every queue.
- **SSRF filter:** `::ffff:0.0.0.0` and the rest of `0.0.0.0/8`, multicast and
  reserved ranges, and private addresses embedded in NAT64 (`64:ff9b::/96`) or
  6to4 (`2002::/16`) addresses are rejected as webhook targets.
- Admin `PATCH /admin/organizations/{id}` stores `plan_tier` lower-cased;
  "Pro" used to get free-tier retention.
- Jobs cancelled because their parent or a workflow dependency failed now get
  `completed_at`, so retention eventually removes them.

### Changed

- `:latest` images are published only after CI passes on a push to `main` of
  this repository (the release workflow runs on `workflow_run` of CI instead of
  on every push; fork pull requests can never publish), one at a time, labelled
  with the commit that was tested.
- Clippy 1.99's new `double_must_use` lint is allowed on tonic's generated code.

### Migrations

- `20261010120000_parent_job_fk_set_null.sql`
- `20261010120100_billing_email_verification.sql`

---

## [0.1.116] - 2026-09-26

Dependency and toolchain maintenance (Dependabot #45, #48). No API or behaviour
change; the full suite, including `tests/qa_regression_tests.rs`, passes on the
combined tree.

### Changed

- Build image: `rust:1.98-bookworm` (was 1.96).
- `jsonwebtoken` 11 (HS256 encode/decode unchanged, so tokens issued by earlier
  versions stay valid), `validator` 0.21, `base64` 0.23, OpenTelemetry 0.33 /
  `tracing-opentelemetry` 0.34 (optional `otel` feature), `serial_test` 4 (dev),
  plus 17 semver-compatible updates in `Cargo.lock`.

---

## [0.1.115] - 2026-09-26

Follow-ups found while fixing clients and docs against 0.1.114.

### Fixed

- **`lease_duration_secs` is optional on `POST /jobs/{id}/heartbeat`.** Omitted,
  it renews for the default claim lease (`WORKER_LEASE_DURATION_SECS`, 30 s). It
  was required, and the Go SDK's `Heartbeat` leaves it out unless the caller sets
  it, so those heartbeats were all 422s. Out-of-range values are still rejected.
- **`413 PAYLOAD_TOO_LARGE` names the plan to upgrade to** (`"upgrade_to":
  "starter"`), like every quota error; it was a bare `true`.
- README: the production compose command listed a `pgbouncer` service that
  `docker-compose.prod.yml` does not define, so it failed with "no such service".

---

## [0.1.114] - 2026-09-26

Fixes from a production QA pass (2026-09-26). Every item was re-verified against
the code before changing it; regression tests are in `tests/qa_regression_tests.rs`.

### Security

- **`permissions` on an API key is rejected instead of ignored.** Spooled keys have
  no per-permission scopes, but `POST /api-keys {"permissions": ["jobs:read"]}`
  returned 201 and a key with full write access. The field is now a 400
  `VALIDATION_ERROR` on create and update; `queues` remains the way to narrow a key.
- **Logout ends the whole session.** Access and refresh tokens from one login share
  a session id (`sid` claim, carried through `/auth/refresh`), and `POST /auth/logout`
  revokes it — so the refresh token no longer keeps minting access tokens for ~24
  days when the client does not send it in the logout body. Tokens issued before
  this release keep the previous per-token behaviour.
- **`rustls` 0.23.45** for [RUSTSEC-2026-0285](https://rustsec.org/advisories/RUSTSEC-2026-0285).

### Fixed

- **`GET /api/v1/events` now streams job events.** It only ever emitted
  `system.health`; it now forwards the organization's realtime events (the same
  Redis channel the WebSocket reads) as named SSE events — `job.created`,
  `job.status`, `job.completed`, `job.failed` — with the documented
  `{"type", "data"}` envelope, honouring `queue`, `job_id`, `events` and the key's
  queue scope. The subscription is live before the first `: connected` frame.
  Capped at 100 streams per organization.
- **`job.failed` is published on every reported failure** (docs: "may retry"), and
  `job.completed` carries the real `duration_ms` (claim → completion) instead of 0.
- **The queue quota counts implicit queues.** A queue exists once it has a config
  row, holds jobs, or is targeted by an active schedule. `max_queues` is enforced
  when an enqueue (REST, bulk, gRPC), schedule or workflow would create a new queue,
  and `GET /organizations/usage` reports the real count (a free org showed "1/2"
  while using 4). Jobs into existing queues are never blocked, so an org already
  over its cap keeps working; configuring an implicit queue is not charged twice.
- **Queue config defaults apply to new jobs.** Jobs that omit `max_retries` /
  `timeout_seconds` take them from `PUT /queues/{name}/config` before falling back
  to the server defaults (REST, bulk, gRPC, webhook ingest, schedules, workflows).
- **Worker outcomes say what happened.** A `lease_id` that does not match a still
  live lease is `409 LEASE_EXPIRED` with a "does not match" message (not "expired");
  completing an already-completed job is `409 CONFLICT` "Job is already completed"
  (was 404).
- **Manual `POST /jobs/{id}/retry` resets `retry_count` to 0** and clears the DLQ
  audit row, like `POST /jobs/dlq/retry`. It used to increment, leaving
  `retry_count > max_retries` so the next failure skipped every retry.
- **Every error response is JSON with `code` and `message`.** Extractor rejections
  (e.g. a missing field on `/billing/portal`), plain-text handler errors ("Invalid
  cron expression", "Schedule not found"), unknown routes and 405s now share the
  standard body; legacy fields such as `error` and `details` are kept. Truncated
  JSON is reported as malformed, not "Request body is empty".
- **Schedule history** rows carry `job_status`, the live status of the job the run
  enqueued; `status: completed` only ever meant the enqueue succeeded.
- **`POST /queues/{name}/pause` on a queue that does not exist is 404** (it created
  a config row that bypassed the queue cap). `DELETE /queues/{name}` on a queue with
  no config but finished jobs is a 409 pointing at `?delete_jobs=true`, not a 404.
- **Billing emails are unique among live organizations** on every create/update
  path, including admin; email login resolves an account by that address and used
  to land in an arbitrary org when two shared it. Comparison is case-insensitive.
- **Admin `GET /admin/organizations` rejects an unknown `sort_by` / `sort_order`**
  with 400 instead of silently sorting by `created_at`.
- **Closed-registration signup message.** Completing signup directly against the API
  without the admin key now explains that signup finishes on the website and that
  the verified signup token was not consumed.
- REST claim's default lease reads `WORKER_LEASE_DURATION_SECS` (30 s, unchanged)
  instead of a hard-coded 30.

### Migration

- `20260926120000_count_implicit_queues.sql` adds `get_org_queue_count()` (loose
  index scan over `jobs(organization_id, queue_name, …)`) and redefines
  `get_org_resource_counts()` to use it.

---

## [0.1.113] - 2026-09-10

Toolchain and dependency maintenance. No API or behaviour change.

### Security

- **`h2` bumped to 0.4.19** for [RUSTSEC-2026-0258](https://rustsec.org/advisories/RUSTSEC-2026-0258)
  (unbounded empty `DATA` frames — an HTTP/2 denial-of-service reachable on any
  public listener). `cargo audit` had started failing on the 0.1.112 tree; the
  advisory is newer than the release, not a regression in it.

### Fixed

- **CI clippy failed on Rust 1.98.** `clippy::result_large_err` now fires on
  `Result<Response, Response>` — the signature axum requires for `from_fn`
  middleware and rejections — because `axum::http::Response<Body>` is exactly
  the lint's 128-byte threshold. The return type is fixed by the framework and
  cannot be boxed, so the lint is allowed in `Cargo.toml` (not in the CI
  invocation, so a local `cargo clippy` matches the runner). Two pre-existing
  `useless_borrows_in_formatting` hits in `tests/real_api_tests.rs` are fixed
  properly.

---

## [0.1.112] - 2026-09-10

Contract and correctness pass driven by an SDK/dashboard parity review: every
finding below is a place where a documented or client-consumed response field
disagreed with what the handler actually did. No endpoint was removed or
renamed, and every response change is additive except where noted.

### Fixed

- **Email signup in `REGISTRATION_MODE=closed` rejected every completion, including
  the marketing-site Pages Function that sends `X-Admin-Key`.** `complete_signup`
  was tightened in 0.1.111 to honour registration controls, but it treated
  anything other than `open` as disabled and never looked at the admin key.
  Production runs `REGISTRATION_MODE=closed` with `EMAIL_SIGNUP_ENABLED=true`, so
  from 0.1.111 until this release every email signup returned
  `403 ACCESS_DENIED`. `POST /organizations` already accepts a matching
  `X-Admin-Key` in closed mode; signup complete now does the same.
  `EMAIL_SIGNUP_ENABLED=false` still blocks the email flow entirely, admin key
  or not, and `invite` mode still returns 403.
- **`GET /auth/check-email` never told the signup page that email signup was off.**
  The marketing form already stops when `signup_enabled === false`, but the
  handler only returned `available`/`exists`, so a disabled flow still sent a
  code and failed at `signup/complete`. The response now includes
  `signup_enabled` from `EMAIL_SIGNUP_ENABLED`.
- **`POST /webhooks/{org_id}/custom` discarded the job id.** The handler already
  computed `returned_id` and whether the insert created a row, then answered
  `200` with an empty body. OpenAPI `WebhookResponse` documents `job_id`,
  `queue_name`, and `status`; the response now sends those fields, all three read
  back from the upsert's `RETURNING`. A replayed delivery therefore reports the
  existing job's real queue and current status (`processing`, `completed`, …)
  rather than the request's queue and a hardcoded `pending`.
- **`GET /jobs` and `GET /jobs/dlq` summaries omitted `job_type` and `last_error`.**
  `JobSummary` carried neither, so any client listing jobs showed a blank type
  column and a blank error column on dead-lettered jobs; the error was reachable
  only through a per-job `GET`. `job_type` is read from `payload.job_type` (there
  is no column) and is an empty string when absent; `last_error` is null when the
  job has never failed.
- **`PUT /queues/{name}/config` treated an omitted field as a request to reset it.**
  The upsert filled omitted values from configuration defaults, so an update that
  sent only `max_retries` re-enabled a paused queue (`enabled` defaulted to true)
  and replaced `settings` with `{}`, discarding the pause metadata stored there.
  Omitted `max_retries`, `default_timeout`, `enabled`, `rate_limit`, and
  `settings` now keep the queue's current values, and an incoming `settings`
  object is merged over the stored one rather than replacing it.
- **`DELETE /queues/{name}?delete_jobs=true` ignored the flag.** The parameter is
  in OpenAPI and the dashboard's "also delete all jobs" checkbox sends it, but the
  handler only ever deleted the `queue_config` row and still returned `409` while
  pending or processing jobs existed. It now deletes the queue's jobs, its
  `dead_letter_queue` rows (which have no foreign key to `jobs`), and the config,
  in one transaction. Without the flag the previous config-only, 409-if-busy
  behaviour is unchanged.
- **`POST /jobs/{id}/dependencies` could mark a job runnable when the dependency
  check failed.** The `check_job_dependencies_met` result used
  `unwrap_or(true)`, so a SQL or decode error was read as "dependencies met" and
  the job was released with its dependencies unsatisfied. The error now fails the
  request.
- **`PUT /organizations/{id}` and `PATCH /admin/organizations/{id}` could silently
  destroy the inbound webhook token.** Both replace `settings` wholesale and
  preserved `webhook_token` through `as_object_mut()`, which is `None` for a JSON
  array, string, or number — so a non-object `settings` body dropped the ingest
  secret even though `POST .../webhook-token/clear` deliberately refuses to remove
  it. A non-object `settings` is now rejected with `400` while a token is
  configured; object bodies keep preserving an omitted token.
- **`POST /organizations/webhook-token/regenerate` reported a token it had not
  stored.** The same `as_object_mut()` guard skipped the write when `settings` was
  a non-object, and the handler still returned the new token, so the caller
  configured a secret the server would never accept. Regeneration now always
  persists into an object.
- **`GET /organizations/usage` returned `500` for free-plan organizations.** Free
  caps workflows at `0`, and `current / 0` is `NaN` (or `Inf` above zero), which
  `serde_json` refuses to serialize. A limit of `0` now means "disabled" and
  reports `percentage: null`, which also stops an infinite percentage from
  raising a bogus "limit reached" warning.

### Changed

- `JobSummary` is documented in OpenAPI with the field names it actually
  serializes: `attempt` (not `retry_count`), plus `max_retries`, `job_type`, and
  `last_error`.

---

## [0.1.111] - 2026-08-16

Remediation of a full-backend audit (35 findings).
Four of the 35 were proved invalid during verification and one new finding was
discovered while implementing.

### Breaking

- **API keys are no longer accepted in the query string on REST endpoints.** Use
  `Authorization: Bearer <key>`. The realtime endpoints (`/api/v1/ws`,
  `/api/v1/events`, `/api/v1/events/jobs/{id}`, `/api/v1/events/queues/{name}`)
  still accept `?token=` / `?api_key=`, because browser `EventSource` and
  `WebSocket` cannot set headers. Query strings are retained by proxy and CDN
  access logs, tracing spans, browser history and `Referer`, which is not an
  acceptable resting place for a credential that defaults to never expiring
  (CWE-598). Query-string auth was never part of the OpenAPI contract.
- `PUT /api/v1/outgoing-webhooks/{id}` with `{"secret": null}` now **clears** the
  signing secret instead of being ignored. Omit the field to keep the current
  value. Clients that serialise unchanged fields as explicit `null` will clear
  secrets they meant to keep.

### Security

- Outgoing-webhook DNS is now resolved by a validating resolver that checks every
  address the HTTP client is about to connect to, on every lookup and on every
  redirect hop. Validating the URL and then letting the client resolve the name
  again independently left a DNS-rebinding window that the previous code's own
  doc comment claimed to close.
- Public and admin rate limits no longer key on the leftmost `X-Forwarded-For`
  entry, which the caller supplies: a rotating header value put every request in
  a fresh bucket, removing rather than degrading the limiter in front of
  `/auth/login`, `/auth/email/*`, `/organizations` and the admin routes. Client
  IP now comes from a configured edge header, or from `X-Forwarded-For` counted
  from the right past a configured number of trusted hops. Default is to trust
  nothing, which is correct for self-hosting.
- A queue-scoped API key can no longer read outgoing-webhook delivery history or
  re-fire deliveries; those rows carry job payloads from every queue and the two
  handlers were missing the `require_unrestricted_key` check the rest of the file
  has.
- Anyone who knew an email address could invalidate that account's in-flight
  login code by requesting a new one, and after five requests in an hour lock the
  account out entirely. Verification now accepts any live code for the address.
  The per-code attempt cap is unchanged, so this grants an attacker no additional
  guesses.
- The API-key cache key is now the full SHA-256 rather than a 64-bit truncation.
  A cache hit is trusted without re-running bcrypt, so that digest was the only
  margin on the cached path.
- `/api/v1/auth/check-email` now validates its input and throttles through Redis
  instead of writing a permanent row per request into `email_login_codes` — a
  table it also scanned twice per request, and which the login path scans on
  every attempt.

### Fixed

- **Billing:** a crash, OOM kill or deploy between claiming a Stripe event and
  running its handler permanently discarded that event — every retry was answered
  `200 OK, already processed`. Claims now record completion, and a stale
  in-flight claim is re-claimable.
- **Billing:** the Stripe signature HMAC is computed over the raw request body
  rather than a lossy UTF-8 conversion of it.
- **Quota:** the bulk-enqueue refund called the increment function with a negative
  count. That function assigns rather than adds across a daily reset, so a refund
  landing after midnight set the day's counter negative and granted free quota,
  and it also decremented the lifetime `total_jobs_created`. Refunds now go
  through a dedicated function that floors at zero, never crosses a reset
  boundary, and leaves lifetime totals alone. Existing drift is repaired by the
  migration, and a `CHECK` constraint prevents recurrence.
- **Quota:** the schedule-trigger, custom-webhook, workflow-create and cron paths
  still used the pre-`v0.1.91` read-then-blind-write pattern and could overshoot
  `jobs_per_day` in proportion to concurrency. All four now use the atomic
  reservation, reserving before insert and refunding on failure.
- **Dead letters:** the stale-worker sweep moved jobs to `deadletter` without
  writing the `dead_letter_queue` audit row — the one dead-letter path of five
  that skipped it, and the one covering "the worker holding this job vanished".
  Every dead-letter path is now atomic in a single statement, so status and audit
  row cannot half-apply. Dead-lettered jobs also clear `lease_expires_at`.
- **Workflows:** a job whose dependency was deleted by retention became invisible
  to both the dequeue predicate and the cancellation sweep — permanently pending
  and permanently counted against `active_jobs`. The sweep now releases such jobs
  after a grace period.
- **Workers:** the built-in worker's heartbeat wrote the deprecated
  `current_jobs`/`max_concurrency` columns, so the API always reported zero active
  jobs and any worker above five concurrent jobs marked itself `degraded`.
- `POST /api/v1/workers/register` accepts an optional `worker_id`, so a restarting
  worker reclaims its row instead of leaking one that occupies the plan's worker
  cap until the reaper clears it. Re-registration is not charged against the cap.
- The `workers_active` gauge no longer drifts negative when an already-offline
  worker is deregistered again.

### Changed

- Outgoing-webhook deliveries are bounded by a semaphore
  (`OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES`, default 64). Delivery tasks were
  spawned without limit from the enqueue and complete hot paths and each held a
  payload clone for up to a minute, so one tenant pointing a webhook at a
  black-holing endpoint could exhaust process memory and sockets.
- **Outgoing webhooks now auto-disable after 20 consecutive failed deliveries**,
  with `last_status = "auto_disabled"`. `failure_count` is also counted once per
  delivery rather than once per attempt — it was previously inflated by the retry
  count and read by nothing.
- `outgoing_webhook_deliveries` and expired `email_login_codes` are covered by the
  per-organization retention sweep. Neither had any retention; delivery rows store
  a copy of the job payload and only the newest 100 per webhook are ever readable.
- `api_keys.last_used` is written at most once per key per five minutes instead of
  once per request. Every authenticated request previously issued an `UPDATE` to
  the same row, serialising requests on that row's lock during authentication.
- Cached per-organization rate limits are invalidated on plan change and on
  organization delete; they were cached for 60 seconds and never invalidated.
- Removed `src/api/middleware/rate_limit.rs`, which was never mounted and failed
  open in every degraded branch while its doc comment claimed the opposite, and
  `EventBroadcaster`, which was never constructed outside its own tests and
  advertised org isolation it did not implement.

### Added

- `OUTGOING_WEBHOOK_MAX_ATTEMPTS` (default 5) and
  `OUTGOING_WEBHOOK_MAX_CONCURRENT_DELIVERIES` (default 64).
- `TRUSTED_CLIENT_IP_HEADER` and `TRUSTED_PROXY_HOPS`. When unset, `CF-Connecting-IP`
  and `X-Real-IP` are consulted by default, so a deployment behind Cloudflare or
  nginx gets per-client rate limiting without configuration; `X-Forwarded-For` is
  used only when `TRUSTED_PROXY_HOPS` says how many entries our own proxies
  appended, and is counted from the right.
- Migration `20260816120000_quota_refund_and_stripe_claim_state.sql`.
- The integration suite can now run without Docker. `TEST_DATABASE_URL` and
  `TEST_REDIS_URL` point the harness at existing services; each test still gets
  its own freshly-migrated database, dropped afterwards. Previously the suite was
  silently unrunnable whenever the Docker engine was unavailable.

### Testing

- Full suite verified on both paths — **1098 passed, 0 failed, 3 ignored** against
  local PostgreSQL 17 + Redis, and identically via testcontainers (PostgreSQL 16,
  the CI path). Clippy and rustfmt clean with `--all-features`.
- Note for future changes: six of the eight files in `tests/` are behind the
  `docker-tests` feature and `default = []`, so **`cargo test` without
  `--all-features` compiles only a fraction of the suite and can report success
  while the integration tests are unbuilt**. Two compile errors in this release
  were only exposed by adding the flag.

## [0.1.110] - 2026-07-19

### Fixed

- Outgoing webhook delivery now performs bounded in-process retries instead of only logging retry intent, and the manual retry endpoint now sends the retry immediately instead of only marking it pending.
- OpenAPI and webhook/gRPC guides now match current request fields, completion webhook envelope shape, gRPC API-key auth, and outgoing webhook headers/events.
- OpenAPI retry/worker schemas now match runtime response bodies and required lease fencing fields.
- REST worker heartbeat and detail responses now use the current worker columns while keeping stable public JSON names (`current_jobs`, `max_concurrency`, `registered_at`).
- Invoice Stripe webhooks no longer advance shared `stripe_last_event_at`, so out-of-order `invoice.*` events cannot suppress a legitimate `subscription.*` plan/status change.

## [0.1.109] - 2026-07-15

### Added

- Optional per-job `completion_webhook_secret` (REST create). When set, completion delivery signs with the same `X-Spooled-Timestamp` / `X-Spooled-Signature` HMAC as org outgoing webhooks. Unset → unsigned (backward compatible).
- `RATE_LIMIT_FAIL_CLOSED` (default `false`). When `true`, Redis missing/errors return HTTP 429 / gRPC `RESOURCE_EXHAUSTED` instead of fail-open. Set `true` on hosted SaaS.

### Fixed

- **BE-15:** `POST /outgoing-webhooks/{id}/retry/{delivery_id}` binds TEXT path ids (was Uuid → Postgres type mismatch / 500).

## [0.1.108] - 2026-07-15

### Fixed

- **Expired-lease deadletter boundary.** Scheduler deadletter sweep and `QueueManager::recover_expired_leases` now use `lease_expires_at <= NOW()`, matching the reclaim path. With `<`, a lease at the exact expiry tick was neither worker-usable nor deadletterable until the next tick.

### Fixed (already on tip / prior)

- `GET /api/v1/jobs` accepts `queue` as a serde alias for `queue_name` (canonical OpenAPI name unchanged).
- `GET /api/v1/jobs/stats` honors optional `queue_name` / `queue` filter (previously org-wide only; query param was ignored).

### Tests

- DST spring-forward gap skip; Europe/Kyiv EET/EEST + fall-back no double-fire (`models/schedule.rs`).

## [0.1.107] - 2026-07-15

### Fixed

- **gRPC/REST/webhook/schedule/workflow default parity.** gRPC Enqueue omit/`<=0` now reads `QUEUE_DEFAULT_MAX_RETRIES` / `QUEUE_DEFAULT_TIMEOUT_SECS` (was hardcoded 3/300). Incoming custom webhooks, schedule create, and workflow job create use the same settings.
- **Admin route rate limit.** Admin API is IP rate-limited via Redis fixed window (60/min) when Redis is configured.
- **Checkout unpaid gate.** `checkout.session.completed` with explicit non-paid `payment_status` is ignored (empty status still allowed for older fixtures).

### Docs

- `certs/README.md` clarifies local-dev key material.

## [0.1.106] - 2026-07-15

### Fixed

- **gRPC Enqueue `max_retries` default.** Omitted proto3 `max_retries` was stored as `0`, so the first failure deadlettered immediately. REST omit uses `QUEUE_DEFAULT_MAX_RETRIES` (3). gRPC now treats `max_retries <= 0` as default `3`, matching the existing `timeout_seconds <= 0 → 300` pattern.

## [0.1.105] - 2026-07-14

### Fixed

- Cron schedule fires now emit `schedule.triggered` + `job.created` outgoing webhooks (scheduler previously only published Redis).
- Bulk enqueue, workflow create, incoming custom webhook ingest, and manual schedule trigger now emit `job.created`.
- gRPC `StreamJobs` / `ProcessJobs` now emit `job.started` / `job.completed` / `job.failed` and per-job `completion_webhook` (parity with unary + REST).
- gRPC unary Fail now fires per-job `completion_webhook` on terminal failure.
- Scheduler cascade cancels (parent/dependency failure) emit `job.cancelled`.
- Outgoing delivery rows persist the signed envelope `id` (retry no longer re-wraps stored envelopes).
- gRPC `GetJob` miss returns `NotFound` instead of empty `{}`.
- `POST /auth/logout` soft-parses empty JSON bodies (no more 422 with `Content-Type: application/json`).
- Job retry returns `404` when missing vs `409` when wrong status.

## [0.1.104] - 2026-07-14

### Fixed

- **Outgoing org webhooks now dispatch on real events.** `OutgoingWebhookService::dispatch_event` was never called from REST or gRPC handlers, so CRUD + `/test` worked while `job.created` / `job.started` / `job.completed` / `job.failed` / `job.cancelled` / `queue.paused` / `queue.resumed` / `worker.registered` / `worker.deregistered` / `schedule.triggered` produced zero deliveries.
- **Per-job `completion_webhook` now fires** on complete and terminal fail (REST + gRPC). Previously the URL was stored but never delivered.
- Outgoing delivery signing aligned with `/outgoing-webhooks/{id}/test` (per-webhook secret + `timestamp.payload` HMAC). Delivery attempts now update `last_triggered_at` / `last_status` / `failure_count`.

## [0.1.103] - 2026-07-14

### Fixed

- Compose zero-touch metrics/Grafana bootstrap (no busybox Exited init helpers).
- gRPC TLS helper stays Up/healthy; `GRPC_TLS_INIT_ONCE` escaped for Compose interpolation.
- Drop fixed container name on TLS helper so `compose run --rm` does not clash with the live stack.

### Changed

- Prefer `BACKEND_IMAGE=:latest` for Portainer Pull and redeploy; public Portainer guide scrubbed of private host paths.

## [0.1.102] - 2026-07-14

### Fixed

- rustfmt `require_lease_id` so CI format gate passes.

## [0.1.101] - 2026-07-14

### Fixed

- Restore workflow unit-test fixtures after adding optional `expires_at` to job definitions.

## [0.1.100] - 2026-07-14

### Security

- Block queue-scoped API keys from org control-plane actions: organization update/delete, members/usage, inbound webhook token read/rotate, billing portal, and outgoing webhook CRUD/test.
- Redact `settings.webhook_token` from `GET /organizations/{id}` for queue-scoped keys.
- Scope `GET /jobs/stats` and `GET /dashboard` aggregates to the caller's queue allow-list.
- Require exact `lease_id` on gRPC complete/fail/renew (and ProcessJobs stream) — empty lease no longer bypasses fencing.
- Reject cross-queue `parent_job_id` dependencies (parent must be same queue).

### Fixed

- Prevent transient REST and gRPC authentication failures while legacy API keys are being backfilled with indexed lookup hashes.
- Schedule resume now enforces the same `max_schedules` quota as create (pause→create→resume can no longer overshoot).
- Cancelled jobs (and workflow-cascade cancels) set `completed_at` so retention cleanup can age them out.
- Cancelled workflows stay terminal: progress trigger no longer flips them back to completed/failed/running.
- Workflow job definitions now persist optional `expires_at` / `expiresAt` onto created jobs.

## [0.1.99] - 2026-07-13

Release-validation follow-up for `0.1.98`.

### Tests

- Update integration tests to assert that leased worker operations require the current lease token.

## [0.1.98] - 2026-07-13

Security hardening for worker queue scope, lease fencing, and image secret handling.

### Security

- Require runtime-mounted gRPC TLS secrets instead of baking tracked certificate material into backend images.
- Block queue-scoped API keys from administering API keys.
- Enforce worker queue scope on REST and gRPC worker lifecycle operations.
- Require the current lease token for worker complete, fail, and heartbeat operations.

## [0.1.97] - 2026-07-12

Security authorization and realtime containment fixes.

### Security

- **Queue-scoped authorization is applied consistently across more operations.**
  Restricted API keys can no longer preserve or grant broader key scopes through
  omitted queue updates, and queue scope is enforced for worker mutations plus
  schedule and workflow visibility and lifecycle operations.
- **Realtime connections now track current authorization more closely.** WebSocket
  and SSE paths revalidate key, organization, expiry, and queue scope during
  protected polling or event delivery; subscription filters are enforced for queue
  and job events, and failures close or suppress streams rather than exposing data.
- **gRPC queue operations use current key state and queue scope.** Streaming and
  worker mutation paths re-check authorization and apply queue restrictions before
  returning or changing jobs.

## [0.1.96] - 2026-07-11

Dependency + toolchain catch-up (all open Dependabot PRs landed).

### Changed

- **Rust deps (Dependabot #39):** sqlx 0.8 → 0.9, hmac 0.12 → 0.13, plus the
  rest of the grouped cargo bump. Compatibility fixes:
  - wrap audited dynamic `ORDER BY` admin list queries in `sqlx::AssertSqlSafe`
    (sqlx 0.9 rejects raw `String` SQL);
  - import `hmac::KeyInit` wherever `Hmac::new_from_slice` is used (hmac 0.13).
- **Docker builder (Dependabot #34):** `rust:1.94-bookworm` → `1.96-bookworm`.
- **CI actions (Dependabot #37 / #27):** `actions/checkout` 6 → 7;
  `softprops/action-gh-release` 2 → 3.

## [0.1.95] - 2026-07-11

Security hardening from the post-F9 adversarial pass (billing, soft-delete, gRPC streams).

### Security

- **Canceled Stripe subscriptions can no longer restore a paid `plan_tier`.**
  `customer.subscription.updated` (and admin/checkout reconcile) mapped tier from
  price alone. After `subscription.deleted` set `plan_tier=free`, a same-or-later
  `updated` with `status=canceled` re-applied the price-mapped paid tier via
  `COALESCE`. Terminal statuses (`canceled` / `unpaid` / `incomplete_expired`)
  now force `free`; `past_due` / `active` / `trialing` still use the price map.
- **Billing portal `return_url` is origin-allowlisted.** Any API-key holder could
  mint a Stripe portal session that redirected the victim to an attacker URL after
  exit. `return_url` must match `CORS_ALLOWED_ORIGINS` (https; http localhost only
  outside production).
- **Soft-deleted orgs stay dead.** Three revival paths closed:
  - email `verify` rejected a pre-delete login code that still carried
    `organization_id` and would mint a fresh Email Login key;
  - admin `POST .../api-keys` refused `plan_tier=deleted` orgs;
  - REST + gRPC auth join `organizations` and reject `plan_tier='deleted'`
    (JWT path checks org status explicitly).
- **gRPC stream auth no longer lasts forever.** `StreamJobs` re-checks
  key active/expiry + org not-deleted ~every 30s and rate-limits every poll;
  `ProcessJobs` re-checks every 32 messages. Revoke now ends open streams.
- **`ProcessJobs` matches unary validation** for empty `worker_id` and 1 MiB
  result size (was unbounded / empty-worker-accepting).

### Known follow-ups (deferred)

- `StreamJobs` claim-then-send on disconnect still leaves the job leased until
  expiry (scheduler reclaim); no eager release.
- No per-org gRPC stream cap (only HTTP/2 `MAX_CONCURRENT_STREAMS`).
- Staging still uses permissive CORS (`RUST_ENV=staging`); only Production
  restricts origins.
- `EMAIL_SIGNUP_ENABLED=false` does not block `POST /organizations` when
  `REGISTRATION_MODE=open`.

## [0.1.94] - 2026-07-11

Closes the last open external-audit finding (F9): lease fencing by `lease_id`.

### Added

- **Lease fencing tokens (audit F9).** Claim/dequeue responses now return the job's
  `lease_id` on every path (REST `POST /jobs/claim` → `ClaimedJob.lease_id`; gRPC
  `Job.lease_id` field 19 on `Dequeue`/`StreamJobs`/`ProcessJobs`). Complete, fail,
  and heartbeat/renew-lease accept an optional `lease_id` (REST body field; gRPC
  `CompleteRequest.lease_id = 4`, `FailRequest.lease_id = 5`,
  `RenewLeaseRequest.lease_id = 4`). When the token is provided, the operation
  succeeds only if it matches the job's *current* lease — a stale completion from a
  superseded lease (even by the same worker, e.g. after a reclaim + re-claim) now
  gets `409 LEASE_EXPIRED` / gRPC `FAILED_PRECONDITION` instead of silently winning.
  Omitting the token preserves the legacy `worker_id` + expiry fence, so existing
  SDKs and workers keep working unchanged; SDK releases that echo the token close
  the gap end-to-end.

### Fixed

- **Latent prepared-statement type collision between the REST and gRPC job-complete
  SQL.** The two paths use a byte-identical SQL string but previously bound the
  `result` parameter with different wire types (TEXT JSON string vs binary JSONB).
  sqlx caches prepared statements per connection keyed by the SQL text, so once one
  path prepared the statement on a pooled connection, the other path's completions
  on that connection failed with `invalid input syntax for type json`. Both gRPC
  complete paths now bind the result as a TEXT JSON string, matching REST.
- Integration-test seed helper inserted organizations with nonexistent
  `plan`/`status` columns and swallowed the error, so the lease-enforcement suite
  silently never seeded (FK failures). Fixed the columns and made seeding failures
  panic; the suite (now 12 tests incl. 3 lease_id-fencing tests) runs for real.

## [0.1.93] - 2026-07-11

Remediation of an external audit (all 10 findings verified against the code first).

### Security

- **Queue scope is now enforced on every path, not just enqueue/claim.** An API key's
  `queues` list is an intra-org least-privilege boundary, but it was only checked when
  creating/claiming jobs. A queue-scoped key could still read, cancel, retry, boost,
  and purge-DLQ jobs, list/pause/delete queue config, receive realtime events, and
  (via workflows/schedules) *enqueue* into queues outside its scope. Scope is now
  enforced uniformly across:
  - REST jobs read/control (`get`, `list`, `cancel`, `retry`, `boost_priority`,
    `list_dlq`, `retry_dlq`, `purge_dlq`, `batch_status`) — out-of-scope jobs are
    invisible (same "not found" as a missing job, no existence leak);
  - REST queues (`list`, `get`, `stats`, `update_config`, `pause`, `resume`, `delete`);
  - indirect enqueue (workflow job definitions, schedule create + trigger);
  - realtime — the WebSocket event fan-out now drops events for out-of-scope queues
    even with no client filter (previously a firehose), and the SSE job/queue streams
    enforce scope;
  - gRPC streaming (`StreamJobs`, `ProcessJobs` per message), which bypassed the check
    the unary `Dequeue` already had.
  Unrestricted keys (empty list or `*`) are unaffected. **Behavior change:** existing
  queue-scoped keys that previously saw/controlled all queues are now restricted to
  their listed queues.
- **A queue-scoped key can no longer mint or broaden a key beyond its own scope.**
  `POST/PUT /api-keys` now rejects granting the `*` wildcard or any queue outside the
  caller's scope (previously a leaked worker key could create an org-wide key). New
  `ApiKeyContext::can_grant_queues`.
- **JWT auth now honors current key expiry and queue scope.** The JWT middleware read
  only `is_active` and trusted the token's cached `queues`, so a JWT could outlive its
  key's `expires_at` and retain a scope the key no longer had. It now reads
  `expires_at` and the current `queues` from the database on every request.
- **Self-serve email signup honors registration controls, and can't revive deleted
  orgs.** `complete_signup` now enforces `EMAIL_SIGNUP_ENABLED` + `REGISTRATION_MODE`
  (previously defined but never checked), and the email-login lookups exclude
  `plan_tier = 'deleted'` organizations so a soft-deleted org can't be reactivated with
  a fresh key.

### Fixed

- **gRPC `ProcessJobs` retry backoff was still in minutes.** The v0.1.91 fix corrected
  the unary `Fail` path but missed the `ProcessJobs` stream fail path, which still used
  `2^retry_count` **minutes** (uncapped). Now `2^min(retry,6)` seconds capped at 60s,
  matching the rest.
- **gRPC dequeue paths now respect paused queues.** The unary/stream/process gRPC claim
  SQL ignored `queue_config.enabled = false`, so gRPC workers drained a queue the REST
  path had paused. All three now skip paused queues.

### Known follow-ups (deferred)

- Lease fencing keys on `worker_id` + expiry, not `lease_id`, so a stale completion
  from a re-leased same-worker job can win. A correct fix requires returning `lease_id`
  to workers (proto + SDK changes) and is tracked separately.
- Frontend `security.astro`/`privacy.astro` overstate DB-TLS and RBAC — corrected in
  the frontend repo separately.

## [0.1.92] - 2026-07-10

Fixes from a second independent audit of the running service.

### Security

- **`/auth/login` no longer bcrypt-scans every prefix-matching key.** The v0.1.90
  `lookup_hash` fast-path was applied to the auth middleware and gRPC but missed the
  login handler, so `POST /api/v1/auth/login` still did `WHERE key_prefix = $1 ...
  LIMIT 100` and bcrypt-verified each candidate — an *unauthenticated* endpoint that
  cost ~seconds of CPU per bogus `sp_live_*` key (a cheap amplification/DoS vector,
  and the per-full-key-hash rate limit doesn't stop an attacker rotating keys). Login
  now resolves via the indexed `lookup_hash` (single row + one bcrypt), with the same
  bounded legacy fallback + lazy backfill as the middleware. Bogus login dropped from
  ~3.3s to ~ms.
- **WebSocket `/ws` no longer re-implements auth, closing a refresh-token bypass.**
  The handler decoded `?token=` itself with `Validation::default()` and no
  token-type check, so it accepted **refresh tokens** (which must never grant data
  access) and scoped the event stream by that token's org instead of the
  `authenticate_api_key` middleware's authenticated `ApiKeyContext` — letting a Bearer
  identity and a `?token` identity disagree (a confused-deputy). `/ws` now scopes to
  the middleware's `ApiKeyContext`, exactly like the SSE handlers. The middleware
  already rejects refresh tokens, blacklisted tokens, and inactive keys, so it is the
  single source of truth; `/ws` also now accepts a plain Bearer API key like SSE.

## [0.1.91] - 2026-07-09

Fixes from an independent third-party audit of the running service.

### Fixed

- **Payload-too-large is now HTTP 413, not 200.** The plan payload-size rejection
  built its JSON body with `Json(..).into_response()`, which defaults to HTTP 200,
  so clients received an `error: payload_too_large` body under a *success* status
  and treated the rejected job as accepted. It now returns 413 with a stable
  `code: "PAYLOAD_TOO_LARGE"`. Affects every path that enforces the plan payload
  size (single/bulk enqueue, workflow jobs, webhooks, schedule trigger).
- **Daily job quota is now enforced atomically on bulk and gRPC enqueue.** Only the
  single `POST /jobs` path used the row-locked `try_increment_daily_jobs`; bulk
  enqueue and gRPC `Enqueue` did a non-atomic check-then-increment, so concurrent
  requests could all pass the check and overshoot `jobs_per_day` (observed 30 for a
  cap of 25). Bulk now atomically reserves the whole batch before inserting and
  refunds the credits for any deduplicated/failed rows (net credit == jobs created);
  gRPC reserves-and-rejects like the single path. Workflow-create and the manual
  schedule trigger still credit the daily counter non-atomically — a bounded race
  gated by their own resource caps — and are tracked as a follow-up.
- **gRPC retry backoff was in minutes; now seconds, matching REST.** A gRPC
  `Fail`/`ProcessJobs` retry scheduled the next attempt at `2^retry_count` **minutes**
  (unbounded — 17 hours by the 10th retry), while REST uses `2^min(retry_count,6)`
  **seconds** capped at 60s. Both gRPC retry paths now use the same seconds-based,
  capped formula.
- **Schedule manual trigger returns the structured 429 on quota.** `POST
  /schedules/{id}/trigger` returned a plain-text 403 when the daily job quota was
  exhausted (and a 403 for oversized payloads), which SDKs misclassified as
  `UNKNOWN_ERROR`. It now returns the same `429 QUOTA_EXCEEDED` / `413
  PAYLOAD_TOO_LARGE` bodies as the direct enqueue path.
- **Expired-lease reclaim uses `<=` on the boundary.** Worker operations require
  `lease_expires_at > NOW()`; the reclaim sweep required `lease_expires_at < NOW()`,
  leaving a lease at exactly `NOW()` neither worker-usable nor reclaimable. Reclaim
  now uses `<=` so the expiry instant is owned by reclaim.

### Audit findings intentionally not changed

- The report's "gRPC complete skips `parent_job_id` child unblock" is a false
  positive: `parent_job_id` children get a `job_dependencies` edge at creation, and
  the `AFTER UPDATE OF status` trigger releases dependents on any completion (REST or
  gRPC). The "admin `null` ignored" and "bogus-key ~2.9s" observations were against a
  deployment predating v0.1.90 (both fixed there, pending redeploy).

## [0.1.90] - 2026-07-09

### Security

- **API-key authentication no longer bcrypt-scans every key sharing a prefix.**
  Every live key shares the `sp_live_` prefix (test keys share `sp_test_`), so the
  indexed lookup on `key_prefix` (first 8 chars) matched effectively all keys:
  authentication read up to 100 candidates and bcrypt-verified each — roughly 100
  bcrypt hashes (~7.7s observed) for a single bogus key, a cheap unauthenticated
  CPU-amplification vector, on both the REST and gRPC paths (gRPC has no auth cache,
  so it paid this on every request). A new indexed `api_keys.lookup_hash`
  (`sha256(plaintext)`, migration `20260709120000`) makes auth a single indexed row
  read plus exactly one bcrypt verify. It is not a security boundary — bcrypt still
  verifies the credential after the lookup. Keys created before this release have a
  NULL `lookup_hash` and are backfilled lazily on their next successful auth (until
  then they use a bounded fallback scan restricted to un-backfilled rows), so no
  offline migration of existing keys is required.

### Fixed

- **`custom_limits` and the Stripe id fields honor an explicit `null` again.** In
  the admin org-update endpoint, `custom_limits: null` (documented to reset to plan
  defaults) and `stripe_customer_id`/`stripe_subscription_id: null` (documented to
  clear) were silently ignored: serde collapsed a present `null` into the same
  `None` as an absent key. A `double_option` deserializer now distinguishes absent
  (keep) from `null` (reset/clear) from a value (set). Resetting `custom_limits` via
  an empty object `{}` continues to work.
- **Concurrent workflow retries no longer double-reset jobs.** `retry` read the
  workflow's `failed` status on the pool *before* opening its transaction, so two
  simultaneous retries could both pass the check and both reset the jobs. The
  workflow row is now selected `FOR UPDATE` inside the transaction, serializing
  concurrent retries — the second observes `running` and is rejected cleanly.

## [0.1.89] - 2026-07-09

### Fixed

- **Workflow retry now restores cascade-cancelled dependents.** When a job
  failed, the dependency sweep cancelled its downstream jobs and marked the
  workflow failed; retry only reset failed/deadletter jobs, so the cancelled
  dependents stayed terminal and the retried workflow could never complete. Retry
  now also resets `cancelled` jobs and recomputes `dependencies_met` from current
  dependency state, so downstream jobs run once their parent re-completes.
- **Cron day-of-month + day-of-week follow standard (Vixie) OR semantics.** When
  BOTH fields are restricted (neither is `*`), the schedule fires when EITHER
  matches (e.g. `0 0 0 15 * 1` = the 15th OR any Monday). Previously it required
  BOTH, firing far less often than users expect.
- **Schedule quota errors return the structured 429 body** with
  `code: "QUOTA_EXCEEDED"` like every other resource, instead of a plain-text
  message SDKs misclassified as `UNKNOWN_ERROR`.
- **gRPC rate limiting fails open on a transient Redis error** instead of
  rejecting a legitimate worker operation.

## [0.1.88] - 2026-07-09

### Fixed

- **Worker operations on an expired lease are now rejected.** `complete`, `fail`,
  and `heartbeat` (REST + gRPC + the ProcessJobs stream) previously succeeded even
  after the job's lease had expired, letting a zombie worker act on a job the
  scheduler had already reclaimed. Every worker-scoped update now requires
  `lease_expires_at > NOW()`; an expired lease returns HTTP 409 `LEASE_EXPIRED`
  (gRPC `FAILED_PRECONDITION`), distinct from 404 not-owned. The REST fail path is
  now a single atomic update (no TOCTOU), gRPC fail inserts a `dead_letter_queue`
  row to match REST, and the lease-recovery ticker runs every 10s (was 30s).

## [0.1.87] - 2026-07-08

### Fixed

- **Workflow retry no longer 500s (for real this time).** `POST /workflows/{id}/retry`
  ran `UPDATE workflows SET ... updated_at = NOW()`, but the `workflows` table has
  no `updated_at` column, so every retry hit `42703 undefined_column` -> 500. The
  v0.1.85 fix only corrected the *jobs*-reset query; this second statement was
  still broken. The column reference is removed, and the job-reset + workflow-status
  + count updates now run in ONE transaction so a failure can no longer leave jobs
  reset to `pending` while the workflow stays `failed`.
- **gRPC Enqueue honors the default job timeout.** proto3 `int32` is `0` when
  `timeout_seconds` is omitted, and the handler clamped that to a 1-second budget,
  so gRPC-enqueued jobs without an explicit timeout deadlettered after 1s. Unset
  now uses the 300s default, matching the REST handler.

## [0.1.86] - 2026-07-08

### Fixed

- **Plan resource caps are now enforced atomically.** Creating workflows, queues,
  workers, API keys, schedules, or webhooks checked the count and inserted in two
  separate statements, so concurrent requests could all pass the check and
  overshoot the per-plan cap. Each create now takes a per-`(org, resource)`
  advisory lock (`pg_advisory_xact_lock`) around the check + insert in one
  transaction, so concurrent creates serialize and the cap holds. (The daily-jobs
  cap was already atomic; `active_jobs` remains a best-effort pre-check since it is
  a transient, self-draining count and lives on the hot enqueue path.)
- **Quota/limit-exceeded now returns `429 Too Many Requests`** with a stable
  `code: "QUOTA_EXCEEDED"` (was `403` with no code, which surfaced as
  `UNKNOWN_ERROR` in the SDKs). The concurrency-race path already returned 429;
  both are now consistent.
- **`POST /queues/{name}/pause` accepts an empty body** (the `reason` field is
  optional; a mandatory JSON extractor previously returned `415`).
- **Queue-config `queue_name` in the body is now optional and ignored** (the
  `{name}` path parameter is authoritative), so clients aren't forced to send a
  redundant field.
- **`GET /admin/stats` reports real `uptime_seconds`** (tracked from process
  start) instead of a hardcoded `0`.
- Removed an unreachable priority clamp in the boost-priority handler (validation
  already caps priority at ±100).

## [0.1.85] - 2026-07-08

### Fixed

- **Workflow retry no longer 500s.** `POST /workflows/{id}/retry` referenced a
  non-existent `error_message` column (the column is `last_error`), so every
  retry of a failed workflow returned `500 DATABASE_ERROR`. The retry feature
  now works.
- **Soft-deleting an organization revokes its API keys.** Admin soft-delete
  marked the plan `deleted` but left every API key valid (auth only checks
  `api_keys.is_active`), so a "deleted" org could keep using the API. Soft-delete
  now deactivates the org's keys and evicts them from the auth cache.
- **Admin org list honors sort_by in every filter combination.** `sort_by` of
  slug/plan_tier/updated_at was silently ignored unless BOTH a plan filter and a
  search term were present; the ordering is now applied in all cases.
- **Manual schedule triggers are recorded in history.** `POST /schedules/{id}/trigger`
  bumped `run_count` but wrote no `schedule_runs` row, so triggered runs were
  missing from `/schedules/{id}/history`. They are now recorded.
- **Day-of-week `7` is accepted as Sunday** in cron expressions (both `0` and `7`
  mean Sunday, per standard cron).

## [0.1.84] - 2026-07-08

### Security

- **`RUST_ENV` now fails safe.** An unset or unrecognized `RUST_ENV` resolves to
  `production` (previously `development`), so a deploy that forgets the variable
  no longer silently disables JWT-secret strength validation and permissive-CORS
  protection. Local development opts in explicitly (`.env.example` sets
  `RUST_ENV=development`).
- **Metrics endpoint exposure is now documented accurately and logged.** The doc
  comment falsely claimed localhost-only access; corrected. When `METRICS_TOKEN`
  is unset the endpoint is unauthenticated (bound to `0.0.0.0` for in-cluster
  scraping), and a startup warning is now emitted so this is visible.

### Fixed

- **Daily job quota is now enforced atomically.** Enqueue checked the daily
  count and incremented it in two separate statements, so concurrent enqueues
  could all pass the check and overshoot the per-plan `jobs_per_day` cap. A new
  row-locked `try_increment_daily_jobs` function does the check-and-increment
  atomically; an over-cap enqueue is rejected and the just-created job removed
  (migration `20260708120000_atomic_daily_quota.sql`).
- **Cron expressions now accept the standard 5-field form** (`min hour dom mon
  dow`) in addition to the 6-field form with leading seconds. Seconds default to
  `0`. This matches the SDK README examples and common cron usage.


## [0.1.83] - 2026-07-08

Fixes from a deep multi-agent + live-traffic bug hunt. Multi-tenant isolation was
audited (static + live cross-org probing) and found clean. Two of these were
reproduced against production before fixing (cron `*/N`, `parent_job_id` gating).

### Fixed — correctness
- **Cron `*/N` fired on the wrong dates for day-of-month and month.** Step matching
  used `value % N == 0`, correct only for 0-based fields; day-of-month and month are
  1-based, so `*/2` day-of-month ran on even days (2,4,6…) instead of 1,3,5…, and
  `1 */3` month ran in Mar/Jun/Sep/Dec instead of Jan/Apr/Jul/Oct. Step now counts
  from each field's minimum.
- **Schedules double-fired during the DST fall-back hour.** `next_run` computed from a
  fire instant returned the repeated wall-clock time one hour later. The next run now
  must be strictly after the previous wall clock.
- **Sparse schedules could stall.** When only date fields didn't match, the search
  crawled a minute at a time and could exhaust the iteration cap (e.g. a once-a-year
  schedule); it now jumps a day at a time.
- **`parent_job_id` children ran immediately instead of after the parent.** The child
  was inserted with `dependencies_met = TRUE` (column default) and no dependency edge.
  Children are now gated and released by the parent's completion (and cancelled by the
  scheduler sweep if the parent fails).
- **Bulk enqueue aborted the whole batch** when two items shared an idempotency key
  (`ON CONFLICT DO UPDATE` affecting a row twice). Items are now deduplicated per key.
- **Retry backoff could overflow.** `2^retry_count` overflowed `i64` for high
  `max_retries`; the exponent is now clamped (the backoff was capped at 60s anyway).
- **`/auth/me` accepted a revoked API key's JWT.** It now checks `is_active`.

### Fixed — atomicity / transactions
- **Workflow creation is now a single transaction** (was per-statement on the pool);
  duplicate job keys are rejected instead of silently collapsing and orphaning jobs.
- **`add_dependencies` cycle check + insert** now run under a per-org advisory lock, so
  concurrent calls can't race to create a cycle that deadlocks jobs.
- **Admin `create_organization`** wraps the org + initial API key in one transaction
  (a failed key insert used to orphan the org and its now-taken slug).
- **Admin `update_organization`** re-reads after Stripe reconcile so the response
  reflects the persisted state instead of a stale pre-reconcile snapshot.
- **Stripe webhook idempotency is now atomic**: the event id is claimed up front via
  `INSERT … ON CONFLICT DO NOTHING` (releasing the claim on handler error so retries
  still reprocess), replacing a SELECT-then-INSERT that let concurrent duplicate
  deliveries both process.

### Fixed — security
- **Email login attempt cap is now race-free.** The per-code lockout was a
  read-then-check-then-increment; parallel verifications could all read a low count and
  all get a guess, amplifying brute force. It is now a single atomic conditional
  `UPDATE … WHERE attempts < MAX`.
- **Revoked API keys could linger in cache for up to an hour.** The cache TTL is reduced
  to 60s and `is_active` is re-checked immediately before caching (the DB read runs
  before the slow bcrypt verify, so a revoke racing that window is no longer papered
  over).
- **Signup: the one-time token was consumed before validation**, so a bad slug or a
  taken email/slug left the user unable to retry. The token is now consumed atomically
  only after validation passes.
- **Login codes could be shadowed by a pending signup token** for the same email; the
  login lookup now excludes `signup:` rows.
- **`retry_dlq` accepted an unbounded id array**; it's now capped at the same safe limit
  as the queue path.

### Fixed — reliability / resources
- **Cron scheduler could exhaust the DB connection pool.** It opened a transaction for
  every due schedule (up to 100) before processing any; with a 25-connection pool the
  scheduler stalled and starved the app. Each schedule is now locked, processed, and
  committed one at a time.
- **WebSocket connection counter leaked upward, permanently locking an org out.** The
  per-org counter was incremented before the upgrade (so aborted handshakes leaked it,
  and its TTL kept being bumped). The increment now happens after a successful upgrade,
  paired with the decrement on close; the pre-upgrade limit check is read-only.
- **WebSocket disconnects leaked a Redis pub/sub task + connection.** The subscriber
  task and ping timer are now aborted on disconnect.
- **Org settings update wiped the webhook token.** Replacing the settings object via
  `PUT` silently dropped `webhook_token`; it is now preserved unless explicitly changed.
- **An IPv6 `HOST` crashed gRPC startup** (bare `host:port` concatenation); the address
  is now built with `SocketAddr::new`.

### Known follow-ups (not in this release)
- Daily/active job quota and the API-key / slug-check counters are still
  check-then-act under high concurrency (bounded overshoot); an atomic
  increment-with-limit needs load testing before shipping.
- `RUST_ENV` still defaults to `development` (production sets it explicitly); the metrics
  endpoint binds all interfaces by design for in-cluster scraping (require `METRICS_TOKEN`).
- The Stripe ordering guard is `<=` on second-granularity timestamps (no finer signal
  available).

---

## [0.1.82] - 2026-07-08

### Fixed
- **Admin hard-delete of an organization no longer fails and no longer destroys
  data partially.** `DELETE /api/v1/admin/organizations/{id}?hard_delete=true`
  ran `DELETE FROM queue_configs`, but the table is `queue_config` (singular),
  so every hard delete errored with a database error — *after* it had already
  deleted the org's jobs, workflows, workers, schedules, api_keys and
  outgoing_webhooks on the connection pool (no transaction), leaving the
  organization row present but its data gone. The delete now runs in a single
  transaction (all-or-nothing) against the correct table, and API-key cache
  invalidation happens only after the transaction commits.
- **Schedule timezone validation now matches the scheduler.** `timezone` was
  validated against a hardcoded ~30-zone list, so valid IANA zones the scheduler
  fully supports (e.g. `Europe/Kyiv`) were rejected at create/update time.
  Validation now uses the full IANA database via chrono-tz — the same engine
  `next_run_after_in_timezone` uses — plus fixed offsets like `+05:30`.

---

## [0.1.81] - 2026-07-08

### Fixed
- **CORS default no longer blocks the dashboard.** The allow-list added in
  0.1.80 shipped a default origin list of
  `spooled.cloud, www.spooled.cloud, app.spooled.cloud`. Production serves the
  dashboard at `dashboard.spooled.cloud` (and `app.spooled.cloud` does not
  exist), and no `CORS_ALLOWED_ORIGINS` was set, so the default took effect and
  the browser blocked *every* dashboard→API call — admin login and normal user
  login included. The default now lists the real topology
  (`spooled.cloud, www.spooled.cloud, dashboard.spooled.cloud`), and
  `CORS_ALLOWED_ORIGINS` is set explicitly in the Kubernetes config so the
  running deployment no longer relies on the code default.

### Notes
- No behavioral change to the CORS mechanism itself (still a strict allow-list,
  never origin reflection) — only the set of permitted origins was corrected.

---

## [0.1.80] - 2026-07-07

### Security
- **CORS no longer reflects the request origin.** Production previously used
  `AllowOrigin::mirror_request()`, which echoes back any `Origin` and is
  equivalent to allowing every site. Origins now come from a configured
  allow-list (`CORS_ALLOWED_ORIGINS`, defaulting to the spooled.cloud apps).
- **Security-headers middleware is now actually mounted.** The middleware
  (`X-Frame-Options`, `X-Content-Type-Options`, `Referrer-Policy`,
  `Content-Security-Policy`, `Permissions-Policy`, and HSTS when
  `ENABLE_HSTS=true`) existed but was never added to the router, so the API
  served none of them.
- **Login rate limit no longer buckets on the key prefix.** Brute-force
  throttling hashed the 8-character key prefix, so every `sp_live_` key shared
  one bucket — five failed attempts locked out login for *all* customers (a
  trivial login DoS). It now buckets on a hash of the full submitted key.
- **Logout fails loud and revokes the refresh token.** When Redis is
  unavailable, logout now returns `503` instead of silently leaving the tokens
  usable, and it blacklists the refresh token supplied by the client so a
  session can no longer survive logout via `/auth/refresh`.
- **`/auth/me` rejects non-access tokens**, matching the token-type separation
  enforced elsewhere.

### Fixed
- **Stripe webhooks are now idempotent and order-safe.** Applied event ids are
  recorded in `processed_stripe_events` (only *after* successful processing, so
  a failed handler still returns 5xx and the retry is applied), and a
  `stripe_last_event_at` ordering guard rejects stale re-deliveries that could
  restore paid state on a cancelled organization.
- **Stripe "Basil" API compatibility.** `current_period_end` and the invoice
  subscription id moved to new locations in the 2025-03-31+ API; both are now
  read from the new and legacy locations, so subscription-period storage and
  invoice recovery stop being silent no-ops on current API versions.
- **Webhook signature verification accepts multiple `v1` signatures**, so
  webhooks are not lost during a Stripe signing-secret rotation.
- **Duplicate-checkout double billing is backstopped.** When a checkout
  supersedes an existing subscription, the previous subscription is cancelled
  instead of continuing to bill.
- **Unmapped Stripe price ids are now alerted** (error-logged) instead of
  silently keeping the current plan tier and hiding entitlement drift.
- **Schedules honor their timezone.** Cron expressions are evaluated against
  the schedule's timezone (IANA name or `±HH:MM` offset) with DST-correct
  next-run computation; they previously always ran in UTC.
- **Explicit cron catch-up policy.** Fires missed while the scheduler was down
  are skipped (the schedule runs once now and advances to the next future
  occurrence) and logged, rather than burst-enqueueing an unbounded backlog.
- **Lease-expiration dead-lettering writes the `dead_letter_queue` audit row**,
  matching the explicit-fail path — jobs that died via worker timeout were
  previously missing from the audit table.
- **Stranded workflow dependents are cancelled** and workflows left in a
  non-terminal state are terminated, so a failed or dead-lettered dependency no
  longer strands its dependents in `pending` forever.
- **DLQ audit rows are cleaned up on retry and purge** — there is no foreign
  key, so they previously accumulated indefinitely.

### Changed
- **Enterprise max payload aligned to the enforced 1 MiB ingest cap** (it was
  advertised as 5 MB, which the ingest validators made unenforceable).
- **`bcrypt` bumped to 0.19.2** for an auth-path panic fix.
- **Kubernetes manifests wire the Stripe billing env the backend actually
  reads** (`STRIPE_SECRET_KEY`, `STRIPE_BILLING_WEBHOOK_SECRET`, price ids).
- **Docs describe tenant isolation accurately** — row-level security is not a
  runtime control in this deployment.

---

## [0.1.79] - 2026-06-16

### Security
- **API key queue scoping now enforced on job operations** — A key created with
  a restricted `queues` list (e.g. `["billing"]`) could still enqueue, bulk
  enqueue, and claim jobs on *any* queue via both REST and gRPC; the scope was
  only checked on worker registration. Scope is now enforced consistently on
  `POST /jobs`, `POST /jobs/bulk`, `POST /jobs/claim`, and the gRPC
  `QueueService.Enqueue` / `QueueService.Dequeue` / `WorkerService.Register`
  RPCs. An empty list or a `*` entry still means "all queues". Violations
  return `403`/`PERMISSION_DENIED`. Added shared `can_access_queue` helpers to
  `ApiKeyContext` and `GrpcAuthContext`.

### Fixed
- **`POST /workers/{id}/heartbeat` returned a raw deserialize error** instead of
  the structured `VALIDATION_ERROR` shape used elsewhere. Switched the handler
  to the validated JSON extractor so missing/invalid fields (e.g. `current_jobs`)
  produce consistent `{"code":"VALIDATION_ERROR","details":[...]}` responses.

### Changed
- **`POST /api-keys` response now echoes the `queues` field** so callers can
  confirm the scope a freshly created key was granted (the value was always
  stored, just not returned).

---

## [0.1.78] - 2026-06-15

### Fixed
- **Signup slug validation always shows "Invalid"** — `/organizations/check-slug`
  and `/organizations/generate-slug` were placed behind the API-key auth
  middleware, so the signup page (which has no account yet) always received a
  401 response. The frontend interpreted the `{"code":"UNAUTHORIZED"}` JSON as
  `{valid: undefined}` and displayed "❌ Invalid" for every auto-generated slug.
  Both endpoints moved to public routes; they are rate-limited independently.

---

## [0.1.77] - 2026-05-06

### Fixed
- **SSE streams appear dead at connect** — All three SSE endpoints
  (`/api/v1/events`, `/api/v1/events/queues/{name}`, `/api/v1/events/jobs/{id}`)
  now emit an immediate `:connected` SSE comment so response headers + first
  body chunk flush before the first poll interval (was 10s/5s/2s). Fixes
  proxy-buffered connections (Cloudflare) and SDK reconnect loops caused by
  short read timeouts seeing no data.

---

## [0.1.76] - 2026-05-05

### Fixed
- **`DATABASE_ERROR 500` on `GET /queues/{name}/stats`** — `AVG(EXTRACT(EPOCH
  FROM interval))` returns `NUMERIC` in PostgreSQL 14+, but the sqlx decode
  expected `FLOAT8`. Queues with at least one completed job triggered the
  error. Added explicit `::FLOAT8` cast to align SQL type with `Option<f64>`.

---

## [0.1.75] - 2026-05-04

### Added
- **Implicit queue discovery** — `/queues` and `/queues/{name}` now surface
  queues that have jobs but no explicit `queue_config` row. Default
  configuration (max_retries, timeout) is synthesised from server settings.
- **Structured field-level validation errors** — JSON body parse failures now
  return `VALIDATION_ERROR` (HTTP 422) with `{field, message, code}` details
  instead of a generic "Invalid JSON" string. Codes: `missing_field`,
  `invalid_type`, `empty_body`, `invalid_json`.
- **JSON 401/403 responses** — Authentication errors now return
  `{"code":"UNAUTHORIZED","message":"..."}` (application/json) instead of
  plain text, consistent with the rest of the API.

### Fixed
- **Duplicate cron error prefix** — `CronSchedule::parse` no longer
  double-prefixes the error string ("Invalid cron expression: Invalid cron
  expression: …").

---

## [0.1.74] - 2026-05-03

### Fixed
- **gRPC worker drain state lost on heartbeat** — Heartbeat SQL now preserves
  `draining` status via a `CASE` expression instead of unconditionally
  overwriting it with `active`.

---

## [0.1.73] and earlier

See git log for history prior to this changelog.
