//! Deleting a queue with its jobs, or an organization, in batches.
//!
//! Every deleted job runs its foreign keys and triggers, so a few hundred
//! thousand of them take longer than a request may. A deletion that is too
//! large for one transaction is stored in `pending_deletions` first, together
//! with what makes it take effect at once: the queue is paused, or the
//! organization retired. A task then deletes the rows, and [`Deleted`] tells
//! the caller whether it was done in time. When the server stops in between,
//! the scheduler of the next one finds the row and carries on.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use sqlx::{PgConnection, PgPool};
use tracing::{error, info};

use crate::announce::{Announcer, ChangedJob};
use crate::api::middleware::limits::lock_resource;
use crate::cache::RedisCache;
use crate::db::repeat_on_conflict;
use crate::outgoing_webhooks::service::Patience;

/// Up to this many rows go in one transaction, all or nothing: well under a
/// second of work.
const ONE_TRANSACTION: i64 = 5_000;

/// Jobs per batch. Each one runs about six triggers.
const JOB_BATCH: i64 = 1_000;

/// Rows per batch of the other tables.
const ROW_BATCH: i64 = 5_000;

/// How long a request waits for its deletion before it answers `202`. The
/// clients' own timeouts and the server's are at 30 seconds.
const WAIT: Duration = Duration::from_secs(10);

/// After this long without a batch, nobody works on a deletion any more.
const ABANDONED_AFTER_SECS: i32 = 60;

/// The `paused_reason` of a queue whose jobs are being deleted.
pub const QUEUE_DELETION_REASON: &str = "The queue is being deleted";

/// Whether the organization (`queue` is `None`), or its queue, is being deleted
/// in batches. The rows that are left are not to be used any more.
///
/// Ask while holding what a new deletion needs too, the row of the organization
/// or the `queues` lock: then the answer stays true until the commit.
pub async fn is_being_deleted(
    conn: &mut PgConnection,
    org_id: &str,
    queue: Option<&str>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pending_deletions \
                        WHERE organization_id = $1 AND queue_name IS NOT DISTINCT FROM $2)",
    )
    .bind(org_id)
    .bind(queue)
    .fetch_one(conn)
    .await
}

/// How far a deletion came while its request waited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    /// Everything is gone.
    Done,
    /// It takes effect already, and the rest of the rows goes in the background.
    Running,
}

impl IntoResponse for Deleted {
    fn into_response(self) -> Response {
        match self {
            Deleted::Done => StatusCode::NO_CONTENT.into_response(),
            Deleted::Running => (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "success": true,
                    "status": "deleting",
                    "message": "The deletion has started and finishes in the background",
                })),
            )
                .into_response(),
        }
    }
}

/// Whether an organization has too many rows for one transaction.
async fn organization_needs_batches(pool: &PgPool, org_id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs WHERE organization_id = $1 OFFSET $2) \
             OR EXISTS (SELECT 1 FROM webhook_deliveries WHERE organization_id = $1 OFFSET $2) \
             OR EXISTS (SELECT 1 FROM outgoing_webhook_deliveries d \
                        JOIN outgoing_webhooks w ON w.id = d.webhook_id \
                        WHERE w.organization_id = $1 OFFSET $2) \
             OR EXISTS (SELECT 1 FROM schedule_runs r \
                        JOIN schedules s ON s.id = r.schedule_id \
                        WHERE s.organization_id = $1 OFFSET $2)",
    )
    .bind(org_id)
    .bind(ONE_TRANSACTION)
    .fetch_one(pool)
    .await
}

/// Delete the jobs a queue has now, and its configuration. `None`: there is no
/// such queue. `defaults` are the retries and timeout of an unconfigured queue.
///
/// In batches, the queue is paused by the transaction that stores the deletion,
/// so no worker starts a job of a deleted queue while they run. A job that is
/// enqueued meanwhile stays, and waits until the deletion is done.
pub async fn delete_queue(
    pool: &Arc<PgPool>,
    announce: &Announcer,
    org_id: &str,
    queue: &str,
    defaults: (i32, i32),
) -> Result<Option<Deleted>, sqlx::Error> {
    let large: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM jobs \
                        WHERE organization_id = $1 AND queue_name = $2 OFFSET $3)",
    )
    .bind(org_id)
    .bind(queue)
    .bind(ONE_TRANSACTION)
    .fetch_one(&**pool)
    .await?;
    if large {
        let id = repeat_on_conflict("store queue deletion", || {
            store_queue_deletion(pool, org_id, queue, defaults)
        })
        .await?;
        return Ok(Some(run_and_wait(pool, announce, id).await));
    }
    let (found, cancelled) =
        repeat_on_conflict("delete queue", || delete_small_queue(pool, org_id, queue)).await?;
    announce_cancelled(announce, org_id, &cancelled);
    Ok(found.then_some(Deleted::Done))
}

/// The jobs that waited for a job this transaction has deleted, and were
/// cancelled by the trigger `cancel_blocked_dependents_of_deleted_job` for it,
/// which writes their history too. The caller announces them after its commit.
///
/// The trigger stamps them with the time of the transaction, which no other
/// transaction shares, and `idx_jobs_finished` finds them by it.
pub async fn cancelled_dependents(
    conn: &mut PgConnection,
    org_id: &str,
) -> Result<Vec<ChangedJob>, sqlx::Error> {
    sqlx::query_as(
        r#"
        SELECT id, queue_name, workflow_id,
               CASE WHEN scheduled_at > NOW() THEN 'scheduled' ELSE 'pending' END AS old_status
        FROM jobs
        WHERE organization_id = $1
          AND status = 'cancelled'
          AND completed_at = NOW()
          AND last_error LIKE 'Dependency job % was deleted before it completed'
        "#,
    )
    .bind(org_id)
    .fetch_all(conn)
    .await
}

/// After the commit of [`cancelled_dependents`], in a request: what finds no place at
/// once waits in a task of its own.
pub fn announce_cancelled(announce: &Announcer, org_id: &str, cancelled: &[ChangedJob]) {
    if cancelled.is_empty() {
        return;
    }
    let later = hold_cancelled(announce, org_id, cancelled);
    later.webhooks().as_ref().clone().spawn_queue_held();
}

fn hold_cancelled(announce: &Announcer, org_id: &str, cancelled: &[ChangedJob]) -> Announcer {
    let later = announce.holding();
    for job in cancelled {
        later.job_cancelled(org_id, job, Some("dependency_deleted"));
    }
    later
}

/// Everything in one transaction. `false`: there is no such queue.
async fn delete_small_queue(
    pool: &PgPool,
    org_id: &str,
    queue: &str,
) -> Result<(bool, Vec<ChangedJob>), sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_resource(&mut tx, org_id, "queues").await?;
    let mut found = false;
    for statement in [
        // The rest of an earlier deletion. First, as its batches lock it first.
        "DELETE FROM pending_deletions WHERE organization_id = $1 AND queue_name = $2",
        "DELETE FROM jobs WHERE organization_id = $1 AND queue_name = $2",
        // No FK from dead_letter_queue.job_id to jobs, so these would linger.
        "DELETE FROM dead_letter_queue WHERE organization_id = $1 AND queue_name = $2",
        "DELETE FROM queue_config WHERE organization_id = $1 AND queue_name = $2",
    ] {
        let rows = sqlx::query(statement)
            .bind(org_id)
            .bind(queue)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        // Leftover dead letters alone are not a queue.
        found |= rows > 0 && !statement.contains("dead_letter_queue");
    }
    let cancelled = cancelled_dependents(&mut tx, org_id).await?;
    tx.commit().await?;
    Ok((found, cancelled))
}

/// Pause the queue and write its deletion down. Returns the deletion's id.
async fn store_queue_deletion(
    pool: &PgPool,
    org_id: &str,
    queue: &str,
    (max_retries, timeout_secs): (i32, i32),
) -> Result<String, sqlx::Error> {
    let mut tx = pool.begin().await?;
    lock_resource(&mut tx, org_id, "queues").await?;
    sqlx::query(
        r#"
        INSERT INTO queue_config (
            id, organization_id, queue_name, max_retries, default_timeout,
            enabled, settings, created_at, updated_at
        )
        VALUES (
            gen_random_uuid()::TEXT, $1, $2, $4, $5, FALSE,
            jsonb_build_object('paused', TRUE, 'paused_at', NOW(), 'paused_reason', $3::TEXT),
            NOW(), NOW()
        )
        ON CONFLICT (organization_id, queue_name) DO UPDATE SET
            enabled = FALSE,
            -- A pause that somebody asked for keeps its reason, and stays if the
            -- configuration outlives the deletion.
            settings = CASE
                WHEN queue_config.enabled THEN queue_config.settings || EXCLUDED.settings
                ELSE queue_config.settings
            END,
            updated_at = NOW()
        "#,
    )
    .bind(org_id)
    .bind(queue)
    .bind(QUEUE_DELETION_REASON)
    .bind(max_retries)
    .bind(timeout_secs)
    .execute(&mut *tx)
    .await?;
    // The newest job there is, not the clock: the servers that enqueue stamp
    // `created_at` with their own.
    let id: String = sqlx::query_scalar(
        r#"
        INSERT INTO pending_deletions (organization_id, queue_name, jobs_until)
        SELECT $1, $2, MAX(created_at) FROM jobs
        WHERE organization_id = $1 AND queue_name = $2
        ON CONFLICT (organization_id, COALESCE(queue_name, '')) DO UPDATE SET
            jobs_until = EXCLUDED.jobs_until,
            requested_at = NOW(),
            worked_at = NOW()
        RETURNING id
        "#,
    )
    .bind(org_id)
    .bind(queue)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Delete an organization with all its data. `None`: there is no such
/// organization. In batches, it is retired by the transaction that stores the
/// deletion: its keys, schedules and webhooks stop at once.
///
/// `stopped` are the subscriptions that were cancelled for this. Nothing is
/// deleted when the organization has got another one since.
pub async fn delete_organization(
    pool: &Arc<PgPool>,
    cache: Option<&RedisCache>,
    announce: &Announcer,
    org_id: &str,
    stopped: &[String],
) -> Result<Result<Option<Deleted>, StillCharged>, sqlx::Error> {
    if organization_needs_batches(pool, org_id).await? {
        let stored = repeat_on_conflict("store organization deletion", || {
            store_organization_deletion(pool, org_id, stopped)
        })
        .await?;
        let Ok((id, key_hashes)) = stored else {
            return Ok(Err(StillCharged));
        };
        evict_api_keys(cache, &key_hashes).await;
        return Ok(Ok(Some(run_and_wait(pool, announce, id).await)));
    }
    let deleted = repeat_on_conflict("delete organization", || {
        delete_small_organization(pool, org_id, stopped)
    })
    .await?;
    let Ok(deleted) = deleted else {
        return Ok(Err(StillCharged));
    };
    // After the commit: a delete that was rolled back must not touch the keys.
    let Some(key_hashes) = deleted else {
        return Ok(Ok(None));
    };
    evict_api_keys(cache, &key_hashes).await;
    Ok(Ok(Some(Deleted::Done)))
}

/// The organization got another subscription after its own were cancelled.
#[derive(Debug)]
pub struct StillCharged;

/// Lock the organization against billing changes for the rest of the transaction,
/// and say whether it has a subscription that is not among `stopped`.
///
/// Deleted with one, the organization would be gone and its customer charged
/// every period. A checkout that is linked after the lock finds it deleted and
/// ends its own subscription.
pub async fn still_charged(
    conn: &mut PgConnection,
    org_id: &str,
    stopped: &[String],
) -> Result<bool, sqlx::Error> {
    // NO KEY: running jobs of the organization go on taking key locks on the row.
    let charged: Option<bool> = sqlx::query_scalar(
        "SELECT (COALESCE(stripe_subscription_id, '') <> '' \
                 AND NOT stripe_subscription_id = ANY($2) \
                 AND COALESCE(stripe_subscription_status, '') \
                     NOT IN ('canceled', 'cancelled', 'incomplete_expired')) \
                OR NOT stripe_superseded_subscription_ids \
                   <@ array_append($2::TEXT[], stripe_subscription_id::TEXT) \
         FROM organizations WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(org_id)
    .bind(stopped)
    .fetch_optional(conn)
    .await?;
    Ok(charged.unwrap_or(false))
}

/// Everything in one transaction. Returns the hashes of the organization's
/// keys, or `None` when it does not exist.
async fn delete_small_organization(
    pool: &PgPool,
    org_id: &str,
    stopped: &[String],
) -> Result<Result<Option<Vec<String>>, StillCharged>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // First, as the batches of an earlier deletion lock it first.
    sqlx::query("DELETE FROM pending_deletions WHERE organization_id = $1")
        .bind(org_id)
        .execute(&mut *tx)
        .await?;
    if still_charged(&mut tx, org_id, stopped).await? {
        return Ok(Err(StillCharged));
    }
    let key_hashes = key_hashes(&mut tx, org_id).await?;
    sqlx::query("DELETE FROM jobs WHERE organization_id = $1")
        .bind(org_id)
        .execute(&mut *tx)
        .await?;
    // Every other table of an organization cascades from its row.
    let rows = sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(org_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(Ok((rows > 0).then_some(key_hashes)))
}

async fn key_hashes(conn: &mut PgConnection, org_id: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT key_hash FROM api_keys WHERE organization_id = $1")
        .bind(org_id)
        .fetch_all(conn)
        .await
}

/// Retire the organization and write its deletion down. Returns the deletion's
/// id and the hashes of the revoked keys.
async fn store_organization_deletion(
    pool: &PgPool,
    org_id: &str,
    stopped: &[String],
) -> Result<Result<(String, Vec<String>), StillCharged>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    if still_charged(&mut tx, org_id, stopped).await? {
        return Ok(Err(StillCharged));
    }
    let key_hashes = retire_organization(&mut tx, org_id).await?;
    let id: String = sqlx::query_scalar(
        "INSERT INTO pending_deletions (organization_id) VALUES ($1) \
         ON CONFLICT (organization_id, COALESCE(queue_name, '')) \
         DO UPDATE SET requested_at = NOW(), worked_at = NOW() \
         RETURNING id",
    )
    .bind(org_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Ok((id, key_hashes)))
}

/// Mark an organization `deleted` and stop everything that acts for it: its API
/// keys, schedules, outgoing webhooks and the token of its incoming one.
/// Returns the hashes of its keys, for [`evict_api_keys`] after the commit.
pub async fn retire_organization(
    conn: &mut PgConnection,
    org_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let key_hashes = key_hashes(&mut *conn, org_id).await?;
    for statement in [
        "UPDATE api_keys SET is_active = false WHERE organization_id = $1",
        "UPDATE schedules SET is_active = FALSE, updated_at = NOW() \
         WHERE organization_id = $1 AND is_active = TRUE",
        "UPDATE outgoing_webhooks SET enabled = FALSE, updated_at = NOW() \
         WHERE organization_id = $1 AND enabled = TRUE",
        // A webhook named by a job has no row in outgoing_webhooks to switch off. One
        // that waits for its next try is `failed`, not `pending`.
        "DELETE FROM outgoing_webhook_deliveries \
         WHERE organization_id = $1 AND webhook_id IS NULL",
        "UPDATE organizations \
         SET plan_tier = 'deleted', settings = settings - 'webhook_token', updated_at = NOW() \
         WHERE id = $1",
    ] {
        sqlx::query(statement)
            .bind(org_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(key_hashes)
}

/// Drop revoked keys from the authentication cache. Without this they work
/// until their entry expires, up to an hour.
pub async fn evict_api_keys(cache: Option<&RedisCache>, key_hashes: &[String]) {
    let Some(cache) = cache else { return };
    for key_hash in key_hashes {
        let prefix = key_hash.get(..16).unwrap_or(key_hash);
        let reverse_key = format!("api_key_reverse:{prefix}");
        if let Ok(Some(lookup_hash)) = cache.get(&reverse_key).await {
            let _ = cache.delete(&format!("api_key:{lookup_hash}")).await;
            let _ = cache.delete(&reverse_key).await;
        }
    }
}

/// Work on a stored deletion in a task of its own, which goes on when the
/// request that started it has been answered or cut off.
async fn run_and_wait(pool: &Arc<PgPool>, announce: &Announcer, id: String) -> Deleted {
    let (pool, announce) = (Arc::clone(pool), announce.clone());
    let mut task = tokio::spawn(async move {
        let finished = finish(&pool, &announce, &id).await;
        if let Err(e) = &finished {
            error!(deletion = %id, error = %e, "A deletion stopped; the scheduler will carry on");
        }
        finished.is_ok()
    });
    match tokio::time::timeout(WAIT, &mut task).await {
        Ok(Ok(true)) => Deleted::Done,
        _ => Deleted::Running,
    }
}

/// Carry on with deletions that nobody works on, because their server stopped
/// or lost its database.
pub async fn finish_abandoned(pool: &PgPool, announce: &Announcer) -> Result<(), sqlx::Error> {
    let abandoned: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM pending_deletions \
         WHERE worked_at < NOW() - make_interval(secs => $1) ORDER BY requested_at LIMIT 100",
    )
    .bind(ABANDONED_AFTER_SECS)
    .fetch_all(pool)
    .await?;
    for id in abandoned {
        info!(deletion = %id, "Carrying on with an unfinished deletion");
        // One that fails must not hold up the others.
        if let Err(e) = finish(pool, announce, &id).await {
            error!(deletion = %id, error = %e, "A deletion stopped; it is tried again");
        }
    }
    Ok(())
}

/// Delete batch by batch until nothing is left, then the row in
/// `pending_deletions` itself.
async fn finish(pool: &PgPool, announce: &Announcer, id: &str) -> Result<(), sqlx::Error> {
    while let Some((org_id, cancelled)) =
        repeat_on_conflict("deletion batch", || delete_batch(pool, id)).await?
    {
        // Between two batches nothing is locked.
        let later = hold_cancelled(announce, &org_id, &cancelled);
        later.webhooks().queue_held(&mut Patience::default()).await;
    }
    Ok(())
}

/// One batch in one transaction: the organization and the jobs of other queues
/// that it cancelled. `None` when the deletion is finished.
async fn delete_batch(
    pool: &PgPool,
    id: &str,
) -> Result<Option<(String, Vec<ChangedJob>)>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // The row's lock keeps a second worker on the same deletion waiting, and
    // its `worked_at` keeps the others away.
    let target: Option<(String, Option<String>)> = sqlx::query_as(
        "UPDATE pending_deletions SET worked_at = clock_timestamp() WHERE id = $1 \
         RETURNING organization_id, queue_name",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((org_id, queue)) = target else {
        return Ok(None);
    };
    let (more, cancelled) = match queue {
        Some(queue) => (
            delete_queue_batch(&mut tx, id, &org_id, &queue).await?,
            cancelled_dependents(&mut tx, &org_id).await?,
        ),
        // Nobody is left to be told.
        None => (
            delete_organization_batch(&mut tx, &org_id).await?,
            Vec::new(),
        ),
    };
    tx.commit().await?;
    Ok(more.then_some((org_id, cancelled)))
}

async fn delete_queue_batch(
    conn: &mut PgConnection,
    id: &str,
    org_id: &str,
    queue: &str,
) -> Result<bool, sqlx::Error> {
    let jobs = sqlx::query(
        r#"
        DELETE FROM jobs
        WHERE id = ANY(ARRAY(
            SELECT id FROM jobs
            WHERE organization_id = $1 AND queue_name = $2
              AND created_at <= (SELECT jobs_until FROM pending_deletions WHERE id = $3)
            LIMIT $4
            FOR UPDATE OF jobs
        ))
        "#,
    )
    .bind(org_id)
    .bind(queue)
    .bind(id)
    .bind(JOB_BATCH)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if jobs > 0 {
        return Ok(true);
    }

    // Their copies in the dead-letter table, which has no foreign key.
    let copies = sqlx::query(
        r#"
        DELETE FROM dead_letter_queue
        WHERE id = ANY(ARRAY(
            SELECT d.id FROM dead_letter_queue d
            WHERE d.organization_id = $1 AND d.queue_name = $2
              AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.id = d.job_id)
            LIMIT $3
        ))
        "#,
    )
    .bind(org_id)
    .bind(queue)
    .bind(ROW_BATCH)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if copies > 0 {
        return Ok(true);
    }

    // The configuration goes last, and only the one that was asked for: one
    // that was changed since then stays, without the pause.
    lock_resource(&mut *conn, org_id, "queues").await?;
    sqlx::query(
        "DELETE FROM queue_config q USING pending_deletions d \
         WHERE d.id = $1 AND q.organization_id = d.organization_id \
           AND q.queue_name = d.queue_name AND q.updated_at <= d.requested_at",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE queue_config \
         SET enabled = TRUE, settings = settings - 'paused' - 'paused_at' - 'paused_reason' \
         WHERE organization_id = $1 AND queue_name = $2 AND settings->>'paused_reason' = $3",
    )
    .bind(org_id)
    .bind(queue)
    .bind(QUEUE_DELETION_REASON)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM pending_deletions WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    info!(org_id = %org_id, queue = %queue, "Queue deleted");
    Ok(false)
}

/// The tables of an organization that can be large: `$1` organization, `$2`
/// batch size. Everything else goes with the organization's own row.
const ORGANIZATION_ROWS: &[(&str, i64)] = &[
    (
        "DELETE FROM jobs WHERE id = ANY(ARRAY( \
             SELECT id FROM jobs WHERE organization_id = $1 LIMIT $2 FOR UPDATE))",
        JOB_BATCH,
    ),
    (
        "DELETE FROM dead_letter_queue WHERE id = ANY(ARRAY( \
             SELECT id FROM dead_letter_queue WHERE organization_id = $1 LIMIT $2))",
        ROW_BATCH,
    ),
    (
        "DELETE FROM webhook_deliveries WHERE id = ANY(ARRAY( \
             SELECT id FROM webhook_deliveries WHERE organization_id = $1 LIMIT $2))",
        ROW_BATCH,
    ),
    (
        "DELETE FROM outgoing_webhook_deliveries WHERE id = ANY(ARRAY( \
             SELECT d.id FROM outgoing_webhooks w \
             JOIN outgoing_webhook_deliveries d ON d.webhook_id = w.id \
             WHERE w.organization_id = $1 LIMIT $2))",
        ROW_BATCH,
    ),
    (
        "DELETE FROM schedule_runs WHERE id = ANY(ARRAY( \
             SELECT r.id FROM schedules s \
             JOIN schedule_runs r ON r.schedule_id = s.id \
             WHERE s.organization_id = $1 LIMIT $2))",
        ROW_BATCH,
    ),
    (
        "DELETE FROM workflows WHERE id = ANY(ARRAY( \
             SELECT id FROM workflows WHERE organization_id = $1 LIMIT $2))",
        ROW_BATCH,
    ),
];

async fn delete_organization_batch(
    conn: &mut PgConnection,
    org_id: &str,
) -> Result<bool, sqlx::Error> {
    for (statement, batch) in ORGANIZATION_ROWS {
        let rows = sqlx::query(*statement)
            .bind(org_id)
            .bind(batch)
            .execute(&mut *conn)
            .await?
            .rows_affected();
        if rows > 0 {
            return Ok(true);
        }
    }
    // The rest cascades, the row in `pending_deletions` included.
    sqlx::query("DELETE FROM organizations WHERE id = $1")
        .bind(org_id)
        .execute(&mut *conn)
        .await?;
    info!(org_id = %org_id, "Organization deleted with all its data");
    Ok(false)
}
