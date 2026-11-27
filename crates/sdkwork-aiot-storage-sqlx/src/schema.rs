//! Device schema bootstrap through engine-aware blocking pools.

use std::collections::{BTreeSet, HashSet};
use std::sync::Mutex;

use sqlx::Row;

use crate::blocking_device_pool::{BlockingDevicePool, DeviceDatabaseEngine};
use crate::{migration_catalog, SqlMigration};
use sdkwork_aiot_storage::IOT_TABLES;

static DEVICE_SCHEMA_INIT: Mutex<()> = Mutex::new(());

pub(crate) fn ensure_device_schema(pool: &BlockingDevicePool) -> Result<(), sqlx::Error> {
    let _init_guard = DEVICE_SCHEMA_INIT
        .lock()
        .expect("device schema init mutex poisoned");

    match pool.engine() {
        DeviceDatabaseEngine::Sqlite => apply_client_local_sqlite_schema(pool),
        DeviceDatabaseEngine::Postgres => validate_authoritative_postgres_schema(pool),
    }
}

fn apply_client_local_sqlite_schema(pool: &BlockingDevicePool) -> Result<(), sqlx::Error> {
    pool.execute_batch_sql(
        "CREATE TABLE IF NOT EXISTS iot_schema_version (
            version TEXT NOT NULL PRIMARY KEY,
            name TEXT NOT NULL,
            schema_version TEXT NOT NULL,
            applied_at TEXT NOT NULL
        )",
    )?;

    let mut applied_versions = pool.run(async { load_applied_schema_versions(pool).await })?;
    bootstrap_legacy_schema_version(pool, &mut applied_versions)?;
    apply_sqlite_migrations(pool, &migration_catalog(), &mut applied_versions)?;
    pool.with_device_transaction(|mut tx, _| {
        Box::pin(async move { crate::row_id_allocator::recover_row_id_allocators(&mut tx).await })
    })?;

    Ok(())
}

fn apply_sqlite_migrations(
    pool: &BlockingDevicePool,
    migrations: &[SqlMigration],
    applied_versions: &mut BTreeSet<String>,
) -> Result<(), sqlx::Error> {
    for migration in migrations {
        if applied_versions.contains(migration.version) {
            continue;
        }
        // SQLite DDL is transactional. Keep the migration and its history row on
        // one connection so a failure cannot leave an unversioned partial schema.
        pool.with_sqlite_transaction(|tx| {
            let migration = migration.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(migration.sql.to_owned()))
                    .execute(&mut **tx)
                    .await?;
                let applied_at = default_timestamp();
                sqlx::query(
                    "INSERT INTO iot_schema_version (version, name, schema_version, applied_at) VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(migration.version)
                .bind(migration.name)
                .bind(migration.schema_version)
                .bind(applied_at)
                .execute(&mut **tx)
                .await?;
                Ok::<(), sqlx::Error>(())
            })
        })?;
        applied_versions.insert(migration.version.to_string());
    }
    Ok(())
}

fn validate_authoritative_postgres_schema(pool: &BlockingDevicePool) -> Result<(), sqlx::Error> {
    let available_tables = pool.run(async {
        sqlx::query_scalar::<_, String>(
            "SELECT table_name
             FROM information_schema.tables
             WHERE table_schema = current_schema()
               AND table_type = 'BASE TABLE'",
        )
        .fetch_all(pool.postgres_pool().expect("postgres pool"))
        .await
    })?;
    let available_tables = available_tables.into_iter().collect::<HashSet<_>>();
    let missing_tables = required_authoritative_postgres_tables()
        .into_iter()
        .filter(|table| !available_tables.contains(*table))
        .collect::<Vec<_>>();

    if missing_tables.is_empty() {
        return pool.with_device_transaction(|mut tx, _| {
            Box::pin(
                async move { crate::row_id_allocator::recover_row_id_allocators(&mut tx).await },
            )
        });
    }

    Err(sqlx::Error::Configuration(
        format!(
            "authoritative AIoT PostgreSQL schema is not lifecycle-ready; missing tables in current_schema(): {}",
            missing_tables.join(", ")
        )
        .into(),
    ))
}

fn required_authoritative_postgres_tables() -> Vec<&'static str> {
    IOT_TABLES
        .iter()
        .map(|table| table.name)
        .chain(["iot_admin_entity", "iot_row_id_allocator"])
        .collect()
}

async fn load_applied_schema_versions(
    pool: &BlockingDevicePool,
) -> Result<BTreeSet<String>, sqlx::Error> {
    let rows = sqlx::query("SELECT version FROM iot_schema_version ORDER BY version ASC")
        .fetch_all(pool.sqlite_pool().expect("sqlite pool"))
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| row.try_get::<String, _>("version").ok())
        .collect())
}

fn bootstrap_legacy_schema_version(
    pool: &BlockingDevicePool,
    applied_versions: &mut BTreeSet<String>,
) -> Result<(), sqlx::Error> {
    if !applied_versions.is_empty() {
        return Ok(());
    }

    let legacy_device_table: i64 = pool.run(async {
        sqlx::query_scalar(
            "SELECT COUNT(1) FROM sqlite_master WHERE type = 'table' AND name = 'iot_device'",
        )
        .fetch_one(pool.sqlite_pool().expect("sqlite pool"))
        .await
    })?;
    if legacy_device_table == 0 {
        return Ok(());
    }

    let available_tables = pool.run(async {
        sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'iot_%'",
        )
        .fetch_all(pool.sqlite_pool().expect("sqlite pool"))
        .await
    })?;
    let available_tables = available_tables.into_iter().collect::<HashSet<_>>();
    let missing_tables = IOT_TABLES
        .iter()
        .map(|table| table.name)
        .filter(|table| !available_tables.contains(*table))
        .collect::<Vec<_>>();
    if !missing_tables.is_empty() {
        return Err(sqlx::Error::Configuration(
            format!(
                "legacy AIoT SQLite schema is incomplete; refusing to skip baseline migration; missing tables: {}",
                missing_tables.join(", ")
            )
            .into(),
        ));
    }

    let Some(migration) = migration_catalog().into_iter().next() else {
        return Ok(());
    };
    record_applied_schema_version(pool, &migration)?;
    applied_versions.insert(migration.version.to_string());
    Ok(())
}

fn record_applied_schema_version(
    pool: &BlockingDevicePool,
    migration: &SqlMigration,
) -> Result<(), sqlx::Error> {
    pool.run(async {
        let applied_at = default_timestamp();
        sqlx::query(
            "INSERT OR IGNORE INTO iot_schema_version (version, name, schema_version, applied_at) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(migration.version)
        .bind(migration.name)
        .bind(migration.schema_version)
        .bind(applied_at)
        .execute(pool.sqlite_pool().expect("sqlite pool"))
        .await?;
        Ok(())
    })
}

fn default_timestamp() -> &'static str {
    "2026-06-01T00:00:00Z"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_version;
    use crate::sqlite_sync::BlockingSqlitePool;

    #[test]
    fn ensure_device_schema_applies_migrations() {
        let sqlite =
            BlockingSqlitePool::connect("file:sdkwork-aiot-schema-test?mode=memory&cache=shared")
                .expect("connect");
        let pool = BlockingDevicePool::Sqlite(sqlite);
        ensure_device_schema(&pool).expect("schema");
        let version = pool
            .run(async {
                sqlx::query_scalar::<_, String>(
                    "SELECT schema_version FROM iot_schema_version LIMIT 1",
                )
                .fetch_optional(pool.sqlite_pool().expect("sqlite pool"))
                .await
            })
            .expect("version query");
        assert_eq!(version.as_deref(), Some(schema_version()));
    }

    #[test]
    fn complete_legacy_sqlite_schema_adopts_baseline_and_applies_later_migrations() {
        let sqlite = BlockingSqlitePool::connect("sqlite::memory:").expect("connect");
        let pool = BlockingDevicePool::Sqlite(sqlite);
        pool.execute_batch_sql(crate::initial_migration_sql())
            .expect("legacy baseline");

        ensure_device_schema(&pool).expect("legacy upgrade");
        let versions: Vec<String> = pool
            .run(async {
                sqlx::query_scalar("SELECT version FROM iot_schema_version ORDER BY version")
                    .fetch_all(pool.sqlite_pool().expect("sqlite pool"))
                    .await
            })
            .expect("versions");
        let expected_versions = migration_catalog()
            .into_iter()
            .map(|migration| migration.version)
            .collect::<Vec<_>>();
        assert_eq!(versions, expected_versions);
    }

    #[test]
    fn incomplete_legacy_sqlite_schema_fails_without_skipping_baseline() {
        let sqlite = BlockingSqlitePool::connect("sqlite::memory:").expect("connect");
        let pool = BlockingDevicePool::Sqlite(sqlite);
        pool.execute_batch_sql(
            "CREATE TABLE iot_schema_version (
                version TEXT NOT NULL PRIMARY KEY,
                name TEXT NOT NULL,
                schema_version TEXT NOT NULL,
                applied_at TEXT NOT NULL
            );
            CREATE TABLE iot_device (id BIGINT NOT NULL PRIMARY KEY);",
        )
        .expect("partial legacy schema");

        let error = ensure_device_schema(&pool).expect_err("incomplete legacy schema");
        assert!(error.to_string().contains("refusing to skip baseline"));
        let versions: i64 = pool
            .run(async {
                sqlx::query_scalar("SELECT COUNT(1) FROM iot_schema_version")
                    .fetch_one(pool.sqlite_pool().expect("sqlite pool"))
                    .await
            })
            .expect("versions");
        assert_eq!(versions, 0);
    }

    #[test]
    fn failed_sqlite_migration_rolls_back_schema_and_history() {
        let sqlite = BlockingSqlitePool::connect("sqlite::memory:").expect("connect");
        let pool = BlockingDevicePool::Sqlite(sqlite);
        pool.execute_batch_sql(
            "CREATE TABLE iot_schema_version (
                version TEXT NOT NULL PRIMARY KEY,
                name TEXT NOT NULL,
                schema_version TEXT NOT NULL,
                applied_at TEXT NOT NULL
            )",
        )
        .expect("history table");
        let migrations = [
            SqlMigration {
                version: "9001",
                name: "atomic_first",
                schema_version: "test",
                sql: "CREATE TABLE atomic_first (id BIGINT NOT NULL PRIMARY KEY)",
            },
            SqlMigration {
                version: "9002",
                name: "atomic_failure",
                schema_version: "test",
                sql: "CREATE TABLE atomic_partial (id BIGINT NOT NULL PRIMARY KEY); INSERT INTO missing_atomic_table VALUES (1)",
            },
        ];
        let mut applied = BTreeSet::new();

        let error = apply_sqlite_migrations(&pool, &migrations, &mut applied)
            .expect_err("second migration must fail");
        assert!(error.to_string().contains("missing_atomic_table"));
        assert_eq!(applied, BTreeSet::from(["9001".to_owned()]));
        let objects: Vec<String> = pool
            .run(async {
                sqlx::query_scalar("SELECT name FROM sqlite_master WHERE name LIKE 'atomic_%'")
                    .fetch_all(pool.sqlite_pool().expect("sqlite pool"))
                    .await
            })
            .expect("objects");
        assert!(!objects.contains(&"atomic_partial".to_owned()));
        assert!(objects.contains(&"atomic_first".to_owned()));
        let versions: Vec<String> = pool
            .run(async {
                sqlx::query_scalar("SELECT version FROM iot_schema_version")
                    .fetch_all(pool.sqlite_pool().expect("sqlite pool"))
                    .await
            })
            .expect("versions");
        assert_eq!(versions, ["9001"]);

        let retry = [SqlMigration {
            version: "9002",
            name: "atomic_retry",
            schema_version: "test",
            sql: "CREATE TABLE atomic_retry (id BIGINT NOT NULL PRIMARY KEY)",
        }];
        apply_sqlite_migrations(&pool, &retry, &mut applied).expect("retry");
        assert!(applied.contains("9002"));
    }

    #[test]
    fn schema_bootstrap_recovers_allocator_above_pre_existing_rows() {
        let sqlite = BlockingSqlitePool::connect("sqlite::memory:").expect("connect");
        let pool = BlockingDevicePool::Sqlite(sqlite);
        ensure_device_schema(&pool).expect("initial schema");
        pool.execute_batch_sql(
            "INSERT INTO iot_admin_entity (
                id, uuid, tenant_id, organization_id, data_scope, entity_kind,
                entity_key, payload_json, status, created_at, updated_at, version
             ) VALUES (41, 'existing-admin', 1, 0, 0, 'settings', 'existing', '{}', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 0);
             UPDATE iot_row_id_allocator SET next_id = 1 WHERE table_name = 'iot_admin_entity';",
        )
        .expect("pre-existing row and stale allocator");

        ensure_device_schema(&pool).expect("recovery bootstrap");
        let allocated = pool
            .with_device_transaction(|mut tx, dialect| {
                Box::pin(async move {
                    crate::row_id_allocator::allocate_row_id(&mut tx, dialect, "iot_admin_entity")
                        .await
                })
            })
            .expect("allocate");
        assert_eq!(allocated, 43);

        pool.execute_batch_sql(
            "DELETE FROM iot_row_id_allocator WHERE table_name = 'iot_admin_entity'",
        )
        .expect("simulate lost allocator state");
        ensure_device_schema(&pool).expect("missing allocator recovery");
        let next_id: i64 = pool
            .run(async {
                sqlx::query_scalar(
                    "SELECT next_id FROM iot_row_id_allocator WHERE table_name = 'iot_admin_entity'",
                )
                .fetch_one(pool.sqlite_pool().expect("sqlite pool"))
                .await
            })
            .expect("allocator state");
        assert_eq!(next_id, 42);

        pool.execute_batch_sql(
            "UPDATE iot_row_id_allocator SET next_id = 100 WHERE table_name = 'iot_admin_entity'",
        )
        .expect("higher allocator mark");
        ensure_device_schema(&pool).expect("preserve higher allocator mark");
        let preserved: i64 = pool
            .run(async {
                sqlx::query_scalar(
                    "SELECT next_id FROM iot_row_id_allocator WHERE table_name = 'iot_admin_entity'",
                )
                .fetch_one(pool.sqlite_pool().expect("sqlite pool"))
                .await
            })
            .expect("allocator state");
        assert_eq!(preserved, 100);
    }

    #[test]
    fn authoritative_postgres_requirements_cover_lifecycle_baseline_tables() {
        let required = required_authoritative_postgres_tables();

        assert_eq!(required.len(), IOT_TABLES.len() + 2);
        assert!(required.contains(&"iot_product"));
        assert!(required.contains(&"iot_device"));
        assert!(required.contains(&"iot_admin_entity"));
        assert!(required.contains(&"iot_row_id_allocator"));
        assert!(!required.contains(&"iot_schema_version"));
    }
}
