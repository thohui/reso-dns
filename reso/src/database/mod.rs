use std::{collections::HashMap, marker::PhantomData, sync::Arc};

use deadpool_sqlite::{Config, Hook, HookError, Pool, Runtime};
use include_dir::{Dir, include_dir};
use rusqlite::Transaction;
use rusqlite_migration::{HookResult, Migrations, MigrationsBuilder};

use crate::{database::models::activity_log, metrics::task::DAY_MS, time::now_millis};

pub mod models;
pub mod query;

const DB_POOL_SIZE: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    #[error("pool error: {0}")]
    Pool(#[from] deadpool_sqlite::PoolError),

    #[error("interact error: {0}")]
    Interact(String),

    #[error("query error: {0}")]
    Query(#[from] rusqlite::Error),

    #[error("migration error: {0}")]
    Migration(#[from] rusqlite_migration::Error),
}

impl DatabaseError {
    pub fn is_unique_constraint_violation(&self) -> bool {
        matches!(
            self,
            DatabaseError::Query(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation
                && err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
        )
    }
}

impl From<deadpool_sqlite::InteractError> for DatabaseError {
    fn from(e: deadpool_sqlite::InteractError) -> Self {
        DatabaseError::Interact(e.to_string())
    }
}

pub struct DatabasePool<T> {
    pool: Pool,
    _marker: PhantomData<T>,
}

impl<T> DatabasePool<T> {
    pub async fn conn(&self) -> Result<deadpool_sqlite::Object, DatabaseError> {
        Ok(self.pool.get().await?)
    }

    pub async fn interact<F, R>(&self, f: F) -> Result<R, DatabaseError>
    where
        F: FnOnce(&mut rusqlite::Connection) -> Result<R, rusqlite::Error> + Send + 'static,
        R: Send + 'static,
    {
        let conn = self.conn().await?;
        let result = conn.interact(f).await??;
        Ok(result)
    }
}

pub struct CoreDb;
pub struct MetricsDb;

pub type CoreDatabasePool = DatabasePool<CoreDb>;
pub type MetricsDatabasePool = DatabasePool<MetricsDb>;

pub async fn connect_core_db(db_path: &str) -> anyhow::Result<CoreDatabasePool> {
    let pool = Config::new(db_path)
        .builder(Runtime::Tokio1)?
        .max_size(DB_POOL_SIZE)
        .post_create(Hook::async_fn(|conn, _| {
            Box::pin(async move {
                conn.interact(|c| {
                    c.execute_batch(
                        r#"
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA foreign_keys = ON;
                PRAGMA busy_timeout = 5000;
                PRAGMA wal_autocheckpoint = 1000;
                PRAGMA optimize=0x10002;
                "#,
                    )
                })
                .await
                .map_err(|e| HookError::message(e.to_string()))?
                .map_err(HookError::Backend)
            })
        }))
        .build()?;

    Ok(CoreDatabasePool {
        pool,
        _marker: PhantomData,
    })
}

pub async fn connect_metrics_db(db_path: &str) -> anyhow::Result<MetricsDatabasePool> {
    let pool = Config::new(db_path)
        .builder(Runtime::Tokio1)?
        .max_size(DB_POOL_SIZE)
        .post_create(Hook::async_fn(|conn, _| {
            Box::pin(async move {
                conn.interact(|c| {
                    c.execute_batch(
                        r#"
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA foreign_keys = ON;
                PRAGMA busy_timeout = 5000;
                PRAGMA wal_autocheckpoint = 200;
                PRAGMA optimize=0x10002;
                "#,
                    )
                })
                .await
                .map_err(|e| HookError::message(e.to_string()))?
                .map_err(HookError::Backend)
            })
        }))
        .build()?;

    Ok(MetricsDatabasePool {
        pool,
        _marker: PhantomData,
    })
}

static CORE_MIGRATIONS: Dir = include_dir!("$CARGO_MANIFEST_DIR/migrations");
static METRICS_MIGRATIONS: Dir = include_dir!("$CARGO_MANIFEST_DIR/metrics_migrations");

pub async fn run_core_db_migrations(connection: &CoreDatabasePool) -> Result<(), DatabaseError> {
    let migrations = MigrationsBuilder::from_directory(&CORE_MIGRATIONS)?.finalize();
    let conn = connection.conn().await?;
    conn.interact(move |c| migrations.to_latest(c)).await??;
    Ok(())
}

// TODO: remove with backfill_client_names_hook
const CLIENT_NAME_MIGRATION: usize = 7;
const CLIENT_NAME_BACKFILL_WINDOW_MS: i64 = 7 * DAY_MS;

const NORMALIZE_MIGRATION: usize = 8;

fn metrics_migrations(client_names: Arc<HashMap<String, String>>) -> Result<Migrations<'static>, DatabaseError> {
    Ok(MigrationsBuilder::from_directory(&METRICS_MIGRATIONS)?
        .edit(CLIENT_NAME_MIGRATION, move |m| {
            let names = client_names.clone();
            m.set_up_hook(move |tx: &Transaction| backfill_client_names_hook(tx, &names))
        })
        .finalize())
}

pub async fn run_metrics_db_migrations(
    connection: &MetricsDatabasePool,
    client_names: Arc<HashMap<String, String>>,
) -> Result<(), DatabaseError> {
    let migrations = metrics_migrations(client_names)?;
    let conn = connection.conn().await?;
    let before = conn
        .interact(move |c| {
            let before = usize::from(&migrations.current_version(c)?);
            if (1..NORMALIZE_MIGRATION).contains(&before) {
                tracing::warn!(
                    "rewriting the activity logs into the new format, this can take a while on large log tables"
                );
            }
            migrations.to_latest(c)?;
            Ok::<_, rusqlite_migration::Error>(before)
        })
        .await??;

    // the rewrite grows the WAL and leaves the old activity log behind as free pages
    if (1..NORMALIZE_MIGRATION).contains(&before) {
        compact_after_rewrite(&conn).await;
    }
    Ok(())
}

async fn compact_after_rewrite(conn: &deadpool_sqlite::Object) {
    let result = conn
        .interact(|c| -> rusqlite::Result<Option<(i64, f64)>> {
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            let free: i64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
            let total: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            let page_size: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            if total == 0 || free * 4 < total {
                return Ok(None);
            }

            let free_mb = free * page_size / 1_048_576;
            tracing::info!("reclaiming {free_mb} MB of free space in the metrics database");
            let started = std::time::Instant::now();
            c.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
            Ok(Some((free_mb, started.elapsed().as_secs_f64())))
        })
        .await;

    match result {
        Ok(Ok(Some((free_mb, secs)))) => tracing::info!("reclaimed {free_mb} MB in {secs:.1}s"),
        Ok(Ok(None)) => {}
        Ok(Err(e)) => tracing::warn!("failed to compact the metrics database: {e:?}"),
        Err(e) => tracing::warn!("failed to compact the metrics database: {e}"),
    }
}

/// TEMP: In the metrics V7 migration we are creating an additional field to store the client_name
/// in the activity_logs. Previously we would add them manually on the data layer.
/// This logic tries to backfill the client_name column with the names.
/// This hook should be removed in a later version.
fn backfill_client_names_hook(tx: &Transaction, names: &HashMap<String, String>) -> HookResult {
    if names.is_empty() {
        return Ok(());
    }

    let since = now_millis() - CLIENT_NAME_BACKFILL_WINDOW_MS;
    tracing::info!(
        "adding client names to the last {} days of activity logs, this can take a while on large log tables",
        CLIENT_NAME_BACKFILL_WINDOW_MS / DAY_MS
    );
    let started = std::time::Instant::now();
    let result = (|| {
        tx.execute_batch("SAVEPOINT backfill_client_names")?;
        let updated = activity_log::backfill_client_names(tx, names, since);
        tx.execute_batch(match updated {
            Ok(_) => "RELEASE backfill_client_names",
            Err(_) => "ROLLBACK TO backfill_client_names; RELEASE backfill_client_names",
        })?;
        updated
    })();

    match result {
        Ok(updated) => tracing::info!(
            "added client names to {updated} activity log rows in {:.1}s",
            started.elapsed().as_secs_f64()
        ),
        Err(e) => tracing::warn!("skipped adding client names to activity logs, older rows stay unnamed: {e:?}"),
    }
    Ok(())
}

#[cfg(test)]
use tempfile::NamedTempFile;

#[cfg(test)]
pub struct CoreDbFixture {
    pub conn: CoreDatabasePool,
    _temp_file: NamedTempFile,
}

#[cfg(test)]
pub(crate) async fn setup_core_test_db() -> anyhow::Result<CoreDbFixture> {
    let _temp_file = NamedTempFile::new()?;
    let db_path = _temp_file.path().to_str().unwrap();
    let conn = connect_core_db(db_path).await?;
    run_core_db_migrations(&conn).await?;
    Ok(CoreDbFixture { _temp_file, conn })
}

#[cfg(test)]
pub struct MetricsDbFixture {
    pub conn: MetricsDatabasePool,
    _temp_file: NamedTempFile,
}

#[cfg(test)]
pub(crate) async fn setup_metrics_test_db() -> anyhow::Result<MetricsDbFixture> {
    let _temp_file = NamedTempFile::new()?;
    let db_path = _temp_file.path().to_str().unwrap();
    let conn = connect_metrics_db(db_path).await?;
    run_metrics_db_migrations(&conn, Arc::default()).await?;
    Ok(MetricsDbFixture { conn, _temp_file })
}

/// Stops at `version`, for testing migrations against older schemas.
#[cfg(test)]
pub(crate) async fn setup_metrics_test_db_at(version: usize) -> anyhow::Result<MetricsDbFixture> {
    let _temp_file = NamedTempFile::new()?;
    let db_path = _temp_file.path().to_str().unwrap();
    let conn = connect_metrics_db(db_path).await?;
    let migrations = metrics_migrations(Arc::default())?;
    conn.conn()
        .await?
        .interact(move |c| migrations.to_version(c, version))
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))??;
    Ok(MetricsDbFixture { conn, _temp_file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    pub async fn test_database_setup() {
        setup_core_test_db().await.unwrap();
    }
}
