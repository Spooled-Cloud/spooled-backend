//! Counters behind the limits on signing in by email.
//!
//! They live in Postgres (`sign_in_counts`), so a limit is the same one on every
//! server and holds while Redis is down or was never there. A bucket is a fixed
//! window: the first count starts it and later ones do not extend it.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use sqlx::PgPool;

use crate::api::AppState;

/// How long a network that has signed in with an address is remembered.
const REMEMBER_SECS: i64 = 90 * 24 * 3600;
/// Buckets of past windows removed per call of [`SignInCounts::prune`]: more
/// than one request creates.
const PRUNE_BATCH: i64 = 100;

/// A name for one counter; see [`SignInCounts::bucket`].
pub(super) struct Bucket(String);

/// Outcome of [`SignInCounts::spend`].
pub(super) enum Spend {
    /// Counted; how often the bucket was used in this window, this time included.
    Counted(i32),
    /// The limit was reached before; the window ends in this many seconds.
    Refused(u64),
}

pub(super) struct SignInCounts<'a> {
    pool: &'a PgPool,
    key: &'a [u8],
}

impl<'a> SignInCounts<'a> {
    pub(super) fn new(state: &'a AppState) -> Self {
        Self {
            pool: state.db.pool(),
            key: state.settings.jwt.secret.as_bytes(),
        }
    }

    /// The counter called `kind` for these values, for example an email address
    /// and a client address. Only a keyed hash of them is stored.
    pub(super) fn bucket(&self, kind: &str, of: &[&str]) -> Bucket {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.key).expect("HMAC takes any key");
        for part in of {
            mac.update(&(part.len() as u64).to_be_bytes());
            mac.update(part.as_bytes());
        }
        Bucket(format!(
            "{kind}:{}",
            hex::encode(mac.finalize().into_bytes())
        ))
    }

    /// Count one use of `bucket`, unless it has reached `limit` in this window.
    /// One statement, so that parallel requests cannot pass the limit together.
    pub(super) async fn spend(
        &self,
        bucket: &Bucket,
        limit: i32,
        window_secs: i64,
    ) -> Result<Spend, sqlx::Error> {
        let counted: Option<i32> = sqlx::query_scalar(
            "INSERT INTO sign_in_counts AS c (bucket, count, resets_at) \
             VALUES ($1, 1, NOW() + make_interval(secs => $3)) \
             ON CONFLICT (bucket) DO UPDATE \
             SET count = CASE WHEN c.resets_at <= NOW() THEN 1 ELSE c.count + 1 END, \
                 resets_at = CASE WHEN c.resets_at <= NOW() \
                             THEN EXCLUDED.resets_at ELSE c.resets_at END \
             WHERE c.resets_at <= NOW() OR c.count < $2 \
             RETURNING count",
        )
        .bind(&bucket.0)
        .bind(limit)
        .bind(window_secs as f64)
        .fetch_optional(self.pool)
        .await?;
        if let Some(count) = counted {
            return Ok(Spend::Counted(count));
        }
        let left: Option<i64> = sqlx::query_scalar(
            "SELECT CEIL(EXTRACT(EPOCH FROM resets_at - NOW()))::BIGINT \
             FROM sign_in_counts WHERE bucket = $1",
        )
        .bind(&bucket.0)
        .fetch_optional(self.pool)
        .await?;
        Ok(Spend::Refused(left.unwrap_or(1).max(1) as u64))
    }

    /// Take back one [`Self::spend`].
    pub(super) async fn give_back(&self, bucket: &Bucket) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE sign_in_counts SET count = count - 1 WHERE bucket = $1 AND count > 0")
            .bind(&bucket.0)
            .execute(self.pool)
            .await?;
        Ok(())
    }

    /// Start `buckets` afresh.
    pub(super) async fn clear(&self, buckets: &[&Bucket]) -> Result<(), sqlx::Error> {
        let names: Vec<&str> = buckets.iter().map(|bucket| bucket.0.as_str()).collect();
        sqlx::query("DELETE FROM sign_in_counts WHERE bucket = ANY($1)")
            .bind(names)
            .execute(self.pool)
            .await?;
        Ok(())
    }

    /// Note that something happened, for [`REMEMBER_SECS`] from now.
    pub(super) async fn remember(&self, bucket: &Bucket) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO sign_in_counts (bucket, count, resets_at) \
             VALUES ($1, 1, NOW() + make_interval(secs => $2)) \
             ON CONFLICT (bucket) DO UPDATE SET count = 1, resets_at = EXCLUDED.resets_at",
        )
        .bind(&bucket.0)
        .bind(REMEMBER_SECS as f64)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// Whether `bucket` was used in its current window.
    pub(super) async fn is_known(&self, bucket: &Bucket) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sign_in_counts \
             WHERE bucket = $1 AND count > 0 AND resets_at > NOW())",
        )
        .bind(&bucket.0)
        .fetch_one(self.pool)
        .await
    }

    /// Remove some buckets whose window is over.
    pub(super) async fn prune(&self) {
        let pruned = sqlx::query(
            "DELETE FROM sign_in_counts WHERE bucket IN ( \
                 SELECT bucket FROM sign_in_counts WHERE resets_at < NOW() \
                 ORDER BY resets_at LIMIT $1 FOR UPDATE SKIP LOCKED)",
        )
        .bind(PRUNE_BATCH)
        .execute(self.pool)
        .await;
        if let Err(e) = pruned {
            tracing::warn!(error = %e, "Failed to remove old sign-in counts");
        }
    }
}
