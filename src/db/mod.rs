//! Database module for Spooled Backend
//!
//! This module handles database connections, migrations, and provides
//! a connection pool for the application.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use sqlx::postgres::{PgPool, PgPoolOptions};
use tracing::{info, warn};

use crate::config::DatabaseSettings;

/// Database wrapper providing connection pool management
#[derive(Clone)]
pub struct Database {
    /// PostgreSQL connection pool
    pool: Arc<PgPool>,
    /// Direct (non-pooled) URL used for migrations when `DATABASE_DIRECT_URL` is set.
    /// Behind PgBouncer in transaction mode the migrator's session-level advisory lock
    /// is not reliable, so migrations bypass the pooler.
    direct_url: Option<String>,
}

impl Database {
    /// Connect to the database with the given settings
    ///
    /// URL is no longer logged to prevent credential exposure in logs
    pub async fn connect(settings: &DatabaseSettings) -> Result<Self> {
        // Check if we should test connections before acquiring (adds ~5ms latency)
        // Default to false in production for better performance
        let test_before_acquire = std::env::var("DATABASE_TEST_BEFORE_ACQUIRE")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);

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

        match &self.direct_url {
            Some(url) => {
                let direct = PgPoolOptions::new()
                    .max_connections(1)
                    .connect(url)
                    .await
                    // Don't include URL in error message to prevent credential exposure
                    .context(
                        "Failed to connect for migrations - check DATABASE_DIRECT_URL configuration",
                    )?;
                let result = run_migrator(&direct).await;
                direct.close().await;
                result?;
            }
            None => run_migrator(&self.pool).await?,
        }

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

    /// Set the organization context for RLS
    ///
    /// The org_id is validated to contain only safe characters before being used.
    /// Strengthened to only allow ASCII alphanumeric (not Unicode)
    pub async fn set_org_context(&self, org_id: &str) -> Result<(), sqlx::Error> {
        // Validate org_id to prevent SQL injection
        // Is_alphanumeric() includes Unicode letters which could bypass filters
        // Now only allow ASCII letters, digits, hyphens, and underscores
        if !org_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            warn!(org_id = %org_id, "Invalid org_id format - rejecting to prevent SQL injection");
            return Err(sqlx::Error::Protocol(
                "Invalid organization ID format".to_string(),
            ));
        }

        // Limit org_id length to prevent buffer overflow attacks
        if org_id.len() > 128 {
            warn!(org_id_len = org_id.len(), "Org ID too long - rejecting");
            return Err(sqlx::Error::Protocol(
                "Organization ID too long".to_string(),
            ));
        }

        // Additional check - org_id should not be empty
        if org_id.is_empty() {
            warn!("Empty org_id - rejecting");
            return Err(sqlx::Error::Protocol(
                "Organization ID cannot be empty".to_string(),
            ));
        }

        sqlx::query("SELECT set_config('app.current_org_id', $1, false)")
            .bind(org_id)
            .execute(&*self.pool)
            .await?;
        Ok(())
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

/// Run a transaction, again when a concurrent one made Postgres roll it back.
/// `run` is the whole transaction, commit included, and must do nothing else:
/// each run starts from the beginning.
pub async fn repeat_on_conflict<T, F, Fut>(what: &'static str, mut run: F) -> sqlx::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = sqlx::Result<T>>,
{
    let mut attempt = 1;
    loop {
        match run().await {
            Err(e) if attempt < MAX_CONFLICT_RUNS && is_conflict(&e) => {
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

/// Apply the embedded migrations.
///
/// `ignore_missing` lets an older image start against a database that a newer release
/// already migrated (the documented rollback): the unknown applied rows are skipped,
/// while checksums of the migrations this binary does know are still validated.
async fn run_migrator(pool: &PgPool) -> Result<()> {
    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);
    migrator.run(pool).await.context("Failed to run migrations")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Integration tests will use testcontainers
    // Unit tests verify basic structure

    #[test]
    fn test_pool_stats_default() {
        let stats = PoolStats { size: 10, idle: 5 };
        assert_eq!(stats.size, 10);
        assert_eq!(stats.idle, 5);
    }
}
