//! Database module for Spooled Backend
//!
//! This module handles database connections, migrations, and provides
//! a connection pool for the application.

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha384};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions};
use sqlx::{Connection, Row};
use tracing::{info, warn};

use crate::config::DatabaseSettings;
use crate::error::AppError;

/// From this idle time on a pooled connection is tested before its next use.
const TEST_AFTER_IDLE: Duration = Duration::from_secs(1);

/// Database wrapper providing connection pool management
#[derive(Clone)]
pub struct Database {
    /// PostgreSQL connection pool
    pool: Arc<PgPool>,
    /// Direct (non-pooled) URL used for migrations when `DATABASE_DIRECT_URL` is set.
    /// A long statement of a migration then neither takes a connection from the
    /// pooler nor meets its timeouts.
    direct_url: Option<String>,
}

impl Database {
    /// Connect to the database with the given settings
    ///
    /// URL is no longer logged to prevent credential exposure in logs
    pub async fn connect(settings: &DatabaseSettings) -> Result<Self> {
        // Test every connection before it is used (adds a round trip to each
        // checkout). Off by default: see `before_acquire` below.
        let test_before_acquire = crate::config::env_flag("DATABASE_TEST_BEFORE_ACQUIRE", false)?;

        info!(
            max_connections = settings.max_connections,
            min_connections = settings.min_connections,
            test_before_acquire = test_before_acquire,
            "Connecting to database"
        );

        let pool = PgPoolOptions::new()
            .max_connections(settings.max_connections)
            .min_connections(settings.min_connections)
            .acquire_timeout(Duration::from_secs(settings.acquire_timeout_secs))
            .idle_timeout(Duration::from_secs(600))
            .max_lifetime(Duration::from_secs(3600))
            .test_before_acquire(test_before_acquire)
            // A restart of the database or a pooler closes the connections in the
            // pool, and each of them was then handed out once and failed its
            // request with a 500. One that has just been idle is tested first; a
            // busy pool hands its connections on faster and pays nothing.
            .before_acquire(move |connection, meta| {
                Box::pin(async move {
                    if !test_before_acquire && meta.idle_for >= TEST_AFTER_IDLE {
                        // An error discards the connection, and another one is used.
                        connection.ping().await?;
                    }
                    Ok(true)
                })
            })
            .connect(&settings.url)
            .await
            // Don't include URL in error message to prevent credential exposure
            .context("Failed to connect to database - check DATABASE_URL configuration")?;

        // Test connection
        sqlx::query("SELECT 1")
            .execute(&pool)
            .await
            .context("Failed to execute test query")?;

        info!("Database connection established");

        Ok(Self {
            pool: Arc::new(pool),
            direct_url: settings.direct_url.clone().filter(|u| !u.trim().is_empty()),
        })
    }

    /// Run database migrations
    pub async fn run_migrations(&self) -> Result<()> {
        info!("Running database migrations");

        let options = match &self.direct_url {
            // Don't include URL in error message to prevent credential exposure
            Some(url) => PgConnectOptions::from_str(url)
                .map_err(|_| anyhow!("DATABASE_DIRECT_URL is not a PostgreSQL URL"))?,
            None => (*self.pool.connect_options()).clone(),
        };
        run_migrator(&options).await?;
        report_missing_checks(&self.pool).await?;

        info!("Migrations completed successfully");
        Ok(())
    }

    /// Get a reference to the connection pool
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Get an Arc reference to the pool for sharing
    pub fn pool_arc(&self) -> Arc<PgPool> {
        Arc::clone(&self.pool)
    }

    /// Health check
    pub async fn health_check(&self) -> Result<bool> {
        match sqlx::query("SELECT 1").execute(&*self.pool).await {
            Ok(_) => Ok(true),
            Err(e) => {
                warn!(error = %e, "Database health check failed");
                Ok(false)
            }
        }
    }

    /// Get connection pool statistics
    pub fn pool_stats(&self) -> PoolStats {
        PoolStats {
            size: self.pool.size(),
            idle: self.pool.num_idle(),
        }
    }

    /// Close the database connection pool gracefully
    pub async fn close(&self) {
        info!("Closing database connection pool");
        self.pool.close().await;
        info!("Database connection pool closed");
    }
}

/// Connection pool statistics
#[derive(Debug, Clone)]
pub struct PoolStats {
    /// Total connections in pool
    pub size: u32,
    /// Idle connections
    pub idle: usize,
}

impl Database {
    /// Create a Database from an existing pool (for testing)
    pub fn from_pool(pool: Arc<PgPool>) -> Self {
        Self {
            pool,
            direct_url: None,
        }
    }
}

/// How often a transaction runs before a conflict is reported.
const MAX_CONFLICT_RUNS: u32 = 5;

/// Whether Postgres rolled the transaction back because of a concurrent one: a
/// deadlock (40P01) or a serialization failure (40001). Nothing of it was
/// applied, so it can run again.
pub fn is_conflict(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == "40P01" || code == "40001")
}

/// What a caller is told when [`takes_no_changes`].
pub const TAKES_NO_CHANGES: &str = "The database takes no changes at the moment, please try again";

/// Whether the database is there but takes no changes for now: it is read-only
/// during a failover (25006), or out of disk, memory or connections (class 53),
/// or no connection of the pool became free. Nothing was applied, and it says
/// nothing about the request, so the answer is "come back later" and not a 500: a
/// worker takes a 500 on a result for a verdict on that result.
pub fn takes_no_changes(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::PoolTimedOut)
        || e.as_database_error()
            .and_then(|db| db.code())
            .is_some_and(|code| code == "25006" || code.starts_with("53"))
}

/// An error that can say whether the transaction may simply run again.
pub trait TransactionError: std::fmt::Display {
    /// See [`is_conflict`].
    fn rolled_back_by_conflict(&self) -> bool;
}

impl TransactionError for sqlx::Error {
    fn rolled_back_by_conflict(&self) -> bool {
        is_conflict(self)
    }
}

impl TransactionError for AppError {
    fn rolled_back_by_conflict(&self) -> bool {
        matches!(self, AppError::Database(e) if is_conflict(e))
    }
}

/// Run a transaction, again when a concurrent one made Postgres roll it back.
/// `run` is the whole transaction, commit included, and must do nothing else:
/// each run starts from the beginning.
pub async fn repeat_on_conflict<T, E, F, Fut>(what: &'static str, mut run: F) -> Result<T, E>
where
    E: TransactionError,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut attempt = 1;
    loop {
        match run().await {
            Err(e) if attempt < MAX_CONFLICT_RUNS && e.rolled_back_by_conflict() => {
                tracing::warn!(what, attempt, error = %e, "Transaction conflict; running it again");
                // Apart, so that the same two do not meet again.
                let pause = u64::from(attempt) * 10 + u64::from(rand::random::<u8>() % 40);
                tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// How long a server waits for another one to finish the migrations. After that
/// it ends with an error, and the next start waits again.
const MIGRATION_WAIT: Duration = Duration::from_secs(600);

/// Apply the embedded migrations, one server at a time.
///
/// `ignore_missing` lets an older image start against a database that a newer release
/// already migrated (the documented rollback): the unknown applied rows are skipped,
/// while checksums of the migrations this binary does know are still validated.
///
/// The migrator's own lock is replaced. A server waited for it inside a `SELECT
/// pg_advisory_lock`, and CREATE INDEX CONCURRENTLY waits for every statement that
/// is older than itself: with two servers starting together each waited for the
/// other, and Postgres ended one of them. Behind a pooler in transaction mode that
/// lock was also taken on one server connection and released on another, and
/// stayed. This one is asked for again and again instead of waited for, and is held
/// by an open transaction on a connection of its own, which keeps no snapshot
/// between its statements and stays on one server connection behind any pooler.
/// The key is the migrator's, so servers of older versions respect it.
///
/// Every ask is a transaction of its own. An index build notes who has a snapshot
/// when it looks, and then waits for the end of their whole transactions: a server
/// that asked again and again in one transaction, and was asking at that moment, held
/// up the build it waited for.
async fn run_migrator(options: &PgConnectOptions) -> Result<()> {
    let connect = || async {
        PgConnection::connect_with(options)
            .await
            .context("Failed to connect for migrations - check the database URL configuration")
    };
    let mut lock_holder = connect().await?;
    let database: String = sqlx::query_scalar("SELECT current_database()::TEXT")
        .fetch_one(&mut lock_holder)
        .await?;
    // A simple query: a prepared one leaves its portal, and with it a snapshot, open.
    // Not the text of 0.1.134, by which `send_older_servers_away` knows that version.
    let try_lock = format!(
        "SELECT pg_try_advisory_xact_lock({}) AS taken",
        migrator_lock_key(&database)
    );
    let started = Instant::now();
    let lock = loop {
        let mut asking = lock_holder
            .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
            .await?;
        sqlx::raw_sql("SET LOCAL idle_in_transaction_session_timeout = 0")
            .execute(&mut *asking)
            .await?;
        let row = sqlx::raw_sql(sqlx::AssertSqlSafe(try_lock.clone()))
            .fetch_one(&mut *asking)
            .await?;
        if row.try_get(0)? {
            break asking;
        }
        asking.rollback().await?;
        if started.elapsed() >= MIGRATION_WAIT {
            bail!(
                "Another session has held the migration lock for {} minutes",
                MIGRATION_WAIT.as_secs() / 60
            );
        }
        if started.elapsed() < MIGRATION_POLL {
            info!("Another server is running the migrations; waiting for it");
        }
        tokio::time::sleep(MIGRATION_POLL).await;
    };

    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true).set_locking(false);
    let mut connection = connect().await?;
    accept_trimmed_files(&mut connection, &migrator).await?;
    let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut connection)
        .await?;
    tokio::select! {
        migrated = migrator.run(&mut connection) => migrated.context("Failed to run migrations")?,
        () = send_older_servers_away(options, migrator_lock_key(&database), backend) => {}
    }
    connection.close().await?;
    lock.rollback().await?;
    lock_holder.close().await?;
    Ok(())
}

/// Before 0.1.61 some migration files ended in up to four more blank lines. Their
/// checksums stand in the databases of those releases, and a newer server
/// refused to start there. Store today's for them; a file that was changed in
/// any other way still stops the start.
async fn accept_trimmed_files(
    connection: &mut PgConnection,
    migrator: &sqlx::migrate::Migrator,
) -> Result<()> {
    let recorded: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut *connection)
        .await?;
    if !recorded {
        return Ok(());
    }
    let applied: Vec<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations")
            .fetch_all(&mut *connection)
            .await?;
    for (version, checksum) in applied {
        let Some(file) = migrator.iter().find(|file| file.version == version) else {
            continue;
        };
        let trimmed = *file.checksum != checksum
            && (1..=4).any(|blank_lines| {
                let released = format!("{}{}", file.sql.as_str(), "\n".repeat(blank_lines));
                Sha384::digest(released.as_bytes()).as_slice() == checksum
            });
        if trimmed {
            info!(version, "Correcting the checksum an old release stored");
            sqlx::query("UPDATE _sqlx_migrations SET checksum = $2 WHERE version = $1")
                .bind(version)
                .bind(&*file.checksum)
                .execute(&mut *connection)
                .await?;
        }
    }
    Ok(())
}

/// Cancel the start of an older server for as long as it holds up a migration;
/// never returns.
///
/// Up to 0.1.133 a server waits for the migrations inside one statement. An
/// index build waits for every statement that is older than itself, that one
/// too, and the lock that ends it is given back after the build: both waited
/// without end, and Postgres sees no deadlock, as the third edge is in this
/// program. 0.1.134 asks for the lock in one long transaction, for whose end a build
/// waits when it meets one of the asks; between them there is no statement to cancel,
/// so its session is ended. The older server stops with an error, and its next start
/// waits for the next build or finds everything done.
async fn send_older_servers_away(options: &PgConnectOptions, key: i64, migrating: i32) {
    let mut connection = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if connection.is_none() {
            connection = PgConnection::connect_with(options).await.ok();
        }
        let Some(session) = &mut connection else {
            continue;
        };
        let cancelled: Result<Vec<bool>, sqlx::Error> = sqlx::query_scalar(
            "SELECT pg_cancel_backend(pid) FROM pg_locks \
             WHERE locktype = 'advisory' AND NOT granted \
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
               AND classid::BIGINT = $1 >> 32 AND objid::BIGINT = $1 & 4294967295 \
               AND pid = ANY(pg_blocking_pids($2)) \
             UNION ALL \
             SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE pid = ANY(pg_blocking_pids($2)) AND query = $3",
        )
        .bind(key)
        .bind(migrating)
        .bind(format!("SELECT pg_try_advisory_xact_lock({key})"))
        .fetch_all(session)
        .await;
        match cancelled {
            Ok(cancelled) if cancelled.is_empty() => {}
            Ok(cancelled) => warn!(
                servers = cancelled.len(),
                "Cancelled the start of a server of an older version: it waited for the \
                 migrations and held them up. It can start again when they are done"
            ),
            Err(e) => {
                warn!(error = %e, "Could not look for servers that hold up the migrations");
                connection = None;
            }
        }
    }
}

/// The checks that a migration leaves out, or leaves unvalidated, when a row does
/// not fit them. The migration is done after that, so every start says so.
const OPTIONAL_CHECKS: [&str; 4] = [
    "workflows_status_check",
    "schedule_runs_status_check",
    "schedules_job_values_check",
    "jobs_dependency_mode_check",
];

async fn report_missing_checks(pool: &PgPool) -> Result<()> {
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM unnest($1::TEXT[]) AS name \
         WHERE NOT EXISTS (SELECT 1 FROM pg_constraint \
                           WHERE conname = name AND convalidated \
                             AND connamespace = current_schema()::regnamespace)",
    )
    .bind(OPTIONAL_CHECKS.as_slice())
    .fetch_all(pool)
    .await?;
    if !missing.is_empty() {
        warn!(
            checks = %missing.join(", "),
            "Some checks of the database do not apply, because a row did not fit them; \
             see \"Checks that were left out\" in the operations guide"
        );
    }
    Ok(())
}

/// How often a server asks for the migration lock.
const MIGRATION_POLL: Duration = Duration::from_millis(250);

/// The advisory lock key of sqlx's migrator: a constant times the CRC-32 of the
/// database name.
fn migrator_lock_key(database: &str) -> i64 {
    let crc = database.bytes().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    });
    0x3d32_ad9e * i64::from(!crc)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Integration tests will use testcontainers
    // Unit tests verify basic structure

    #[test]
    fn migrator_lock_key_is_a_crc_32() {
        // The check value of CRC-32/ISO-HDLC.
        assert_eq!(migrator_lock_key("123456789"), 0x3d32_ad9e * 0xCBF4_3926);
    }

    #[test]
    fn test_pool_stats_default() {
        let stats = PoolStats { size: 10, idle: 5 };
        assert_eq!(stats.size, 10);
        assert_eq!(stats.idle, 5);
    }
}
