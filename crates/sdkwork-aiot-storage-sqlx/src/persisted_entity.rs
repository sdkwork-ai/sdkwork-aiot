use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use sdkwork_aiot_storage::{
    AiotOffsetListResult, AiotStorageAssociation, AiotTwinPropertyUpsertCommand,
    OffsetListPageParams,
};
use sqlx::Row;

use crate::blocking_device_pool::{BlockingDevicePool, DeviceDatabaseEngine, DeviceDbTransaction};
use crate::dialect_sql::{adapt_placeholders_with_casts, adapt_sqlite_placeholders, SqlCast};
use crate::row_id_allocator::{allocate_row_id, allocate_row_id_range};
use crate::schema::ensure_device_schema;
use crate::sqlite_sync::{sqlite_connect_url, BlockingSqlitePool};
use crate::{SqlBindValue, SqlDialect};

const ENTITY_STATUS_ACTIVE: i32 = 1;
const ENTITY_INSERT_BATCH_SIZE: usize = 64;
const ENTITY_INSERT_BIND_COUNT: usize = 11;
static NEXT_IN_MEMORY_DATABASE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedEntityRecord {
    pub entity_kind: String,
    pub entity_key: String,
    pub payload_json: String,
}

/// Requests a transaction-local ordinal range for one entity kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedEntityOrdinalAllocation {
    /// Entity kind used to scope the public ordinal allocator.
    pub entity_kind: String,
    /// Number of ordinals to reserve. Must be greater than zero.
    pub count: usize,
}

/// A committed ordinal range returned by an atomic entity creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedEntityOrdinalRange {
    /// Entity kind that owns the range.
    pub entity_kind: String,
    /// First public ordinal in the range.
    pub first_ordinal: i64,
    /// Number of contiguous ordinals in the range.
    pub count: usize,
}

/// One exact-key or key-prefix deletion in an entity-store transaction.
#[derive(Clone)]
pub enum PersistedEntityDeletion {
    ExactKey {
        entity_kind: String,
        entity_key: String,
    },
    KeyPrefix {
        entity_kind: String,
        key_prefix: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistedEntityStatusFilter {
    Include(Vec<String>),
    Exclude(Vec<String>),
}

/// Inputs for an atomic entity revision swap and its dependent twin writes.
pub struct PersistedEntityTwinSwapCommand<'a, F, A, T> {
    pub association: &'a AiotStorageAssociation,
    pub entity_kind: &'a str,
    pub entity_key: &'a str,
    pub expected_revision: Option<i64>,
    pub payload_for_revision: F,
    pub additional_entities_for_revision: A,
    pub twin_properties_for_revision: T,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedEntityError {
    PersistenceFailure,
    NotFound,
    Duplicate,
    RevisionConflict { expected: i64, actual: i64 },
}

impl From<sqlx::Error> for PersistedEntityError {
    fn from(_: sqlx::Error) -> Self {
        Self::PersistenceFailure
    }
}

#[allow(dead_code)]
enum PersistedEntityTxError {
    Repo(PersistedEntityError),
    Sql(sqlx::Error),
}

impl From<sqlx::Error> for PersistedEntityTxError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sql(error)
    }
}

impl PersistedEntityTxError {
    fn into_repo(self) -> PersistedEntityError {
        match self {
            Self::Repo(error) => error,
            Self::Sql(_) => PersistedEntityError::PersistenceFailure,
        }
    }
}

async fn insert_entity_batch(
    tx: &mut DeviceDbTransaction<'_>,
    dialect: SqlDialect,
    association: &AiotStorageAssociation,
    records: &[PersistedEntityRecord],
    now: &str,
) -> Result<(), sqlx::Error> {
    if records.is_empty() {
        return Ok(());
    }
    let last_id = allocate_row_id_range(tx, dialect, "iot_admin_entity", records.len()).await?;
    let count = i64::try_from(records.len())
        .map_err(|_| sqlx::Error::Configuration("entity insert batch size exceeds i64".into()))?;
    let first_id = last_id
        .checked_sub(count)
        .and_then(|value| value.checked_add(1))
        .ok_or_else(|| sqlx::Error::Configuration("entity row-id space exhausted".into()))?;

    let mut sql = String::from(
        "INSERT INTO iot_admin_entity (
            id, uuid, tenant_id, organization_id, data_scope, entity_kind, entity_key,
            payload_json, status, created_at, updated_at, version
        ) VALUES ",
    );
    let mut casts = Vec::with_capacity(records.len() * 2);
    for (index, _) in records.iter().enumerate() {
        let base = index * ENTITY_INSERT_BIND_COUNT + 1;
        if index > 0 {
            sql.push(',');
        }
        sql.push_str(&format!(
            "(?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{}, 0)",
            base,
            base + 1,
            base + 2,
            base + 3,
            base + 4,
            base + 5,
            base + 6,
            base + 7,
            base + 8,
            base + 9,
            base + 10
        ));
        casts.push((base + 9, SqlCast::Timestamp));
        casts.push((base + 10, SqlCast::Timestamp));
    }
    let sql = adapt_placeholders_with_casts(dialect, &sql, &casts);

    let mut binds = Vec::with_capacity(records.len() * ENTITY_INSERT_BIND_COUNT);
    for (index, record) in records.iter().enumerate() {
        let offset = i64::try_from(index).map_err(|_| {
            sqlx::Error::Configuration("entity insert batch index exceeds i64".into())
        })?;
        let id = first_id
            .checked_add(offset)
            .ok_or_else(|| sqlx::Error::Configuration("entity row-id space exhausted".into()))?;
        binds.extend([
            SqlBindValue::Int64(id),
            SqlBindValue::Text(sdkwork_utils_rust::uuid()),
            SqlBindValue::Int64(association.tenant_id),
            SqlBindValue::Int64(association.organization_id),
            SqlBindValue::Int64(i64::from(association.data_scope)),
            SqlBindValue::Text(record.entity_kind.clone()),
            SqlBindValue::Text(record.entity_key.clone()),
            SqlBindValue::Text(record.payload_json.clone()),
            SqlBindValue::Int64(i64::from(ENTITY_STATUS_ACTIVE)),
            SqlBindValue::Text(now.to_string()),
            SqlBindValue::Text(now.to_string()),
        ]);
    }

    let inserted = match tx {
        DeviceDbTransaction::Sqlite(connection) => {
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
            for bind in &binds {
                query = match bind {
                    SqlBindValue::Text(value) => query.bind(value),
                    SqlBindValue::Int64(value) => query.bind(*value),
                    SqlBindValue::Null => query.bind(None::<String>),
                };
            }
            query.execute(&mut **connection).await?.rows_affected()
        }
        DeviceDbTransaction::Postgres(connection) => {
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
            for bind in &binds {
                query = match bind {
                    SqlBindValue::Text(value) => query.bind(value),
                    SqlBindValue::Int64(value) => query.bind(*value),
                    SqlBindValue::Null => query.bind(None::<String>),
                };
            }
            query.execute(&mut **connection).await?.rows_affected()
        }
    };
    let expected = u64::try_from(records.len())
        .map_err(|_| sqlx::Error::Configuration("entity insert batch size exceeds u64".into()))?;
    if inserted != expected {
        return Err(sqlx::Error::Protocol(format!(
            "entity insert affected {inserted} rows, expected {expected}"
        )));
    }
    Ok(())
}

async fn create_entities_in_transaction<F>(
    tx: &mut DeviceDbTransaction<'_>,
    dialect: SqlDialect,
    association: &AiotStorageAssociation,
    allocations: &[PersistedEntityOrdinalAllocation],
    build_entity: &mut F,
) -> Result<Vec<PersistedEntityOrdinalRange>, PersistedEntityTxError>
where
    F: FnMut(
        &[PersistedEntityOrdinalRange],
        usize,
        usize,
        i64,
    ) -> Result<PersistedEntityRecord, PersistedEntityError>,
{
    let mut ranges = Vec::with_capacity(allocations.len());
    for allocation in allocations {
        let count = i64::try_from(allocation.count)
            .map_err(|_| PersistedEntityTxError::Repo(PersistedEntityError::PersistenceFailure))?;
        let allocator_key = format!(
            "iot_admin_entity:{}:{}:{}",
            allocation.entity_kind, association.tenant_id, association.organization_id
        );
        let last_ordinal =
            allocate_row_id_range(tx, dialect, &allocator_key, allocation.count).await?;
        let first_ordinal = last_ordinal
            .checked_sub(count)
            .and_then(|value| value.checked_add(1))
            .ok_or_else(|| {
                PersistedEntityTxError::Repo(PersistedEntityError::PersistenceFailure)
            })?;
        ranges.push(PersistedEntityOrdinalRange {
            entity_kind: allocation.entity_kind.clone(),
            first_ordinal,
            count: allocation.count,
        });
    }

    let now = current_timestamp();
    let mut batch = Vec::with_capacity(ENTITY_INSERT_BATCH_SIZE);
    for (allocation_index, range) in ranges.iter().enumerate() {
        for item_index in 0..range.count {
            let item_ordinal = i64::try_from(item_index).map_err(|_| {
                PersistedEntityTxError::Repo(PersistedEntityError::PersistenceFailure)
            })?;
            let ordinal = range
                .first_ordinal
                .checked_add(item_ordinal)
                .ok_or_else(|| {
                    PersistedEntityTxError::Repo(PersistedEntityError::PersistenceFailure)
                })?;
            let record = build_entity(&ranges, allocation_index, item_index, ordinal)
                .map_err(PersistedEntityTxError::Repo)?;
            if record.entity_kind != range.entity_kind {
                return Err(PersistedEntityTxError::Repo(
                    PersistedEntityError::PersistenceFailure,
                ));
            }
            batch.push(record);
            if batch.len() == ENTITY_INSERT_BATCH_SIZE {
                insert_entity_batch(tx, dialect, association, &batch, &now).await?;
                batch.clear();
            }
        }
    }
    if !batch.is_empty() {
        insert_entity_batch(tx, dialect, association, &batch, &now).await?;
    }
    Ok(ranges)
}

pub struct PersistedEntityRepository {
    db: BlockingDevicePool,
}

impl PersistedEntityRepository {
    pub fn new_in_memory() -> Result<Self, sqlx::Error> {
        let database_id = NEXT_IN_MEMORY_DATABASE.fetch_add(1, Ordering::Relaxed);
        Self::open(format!(
            "file:sdkwork-aiot-admin-entity-{database_id}?mode=memory&cache=shared"
        ))
    }

    pub fn from_blocking_pool(db: BlockingDevicePool) -> Result<Self, sqlx::Error> {
        ensure_device_schema(&db)?;
        Ok(Self { db })
    }

    pub fn open(path_or_uri: impl AsRef<std::path::Path>) -> Result<Self, sqlx::Error> {
        let url = sqlite_connect_url(path_or_uri.as_ref().to_string_lossy().as_ref());
        let sqlite = BlockingSqlitePool::connect(&url)?;
        Self::from_blocking_pool(BlockingDevicePool::Sqlite(sqlite))
    }

    pub(crate) fn blocking_pool(&self) -> BlockingDevicePool {
        self.db.clone()
    }

    pub fn next_entity_ordinal(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
    ) -> Result<i64, PersistedEntityError> {
        let association = association.clone();
        let allocator_key = format!(
            "iot_admin_entity:{}:{}:{}",
            entity_kind, association.tenant_id, association.organization_id
        );
        self.db
            .with_device_transaction(|mut tx, dialect| {
                let allocator_key = allocator_key.clone();
                Box::pin(async move { allocate_row_id(&mut tx, dialect, &allocator_key).await })
            })
            .map_err(|_| PersistedEntityError::PersistenceFailure)
    }

    /// Atomically reserves public ordinals and inserts newly built entities.
    ///
    /// Ordinal ranges are allocated inside the same transaction as every insert.
    /// The callback receives all reserved ranges, its allocation and item indexes,
    /// and the current ordinal; it must return an entity whose kind matches the
    /// allocation. Inserts are flushed in bounded batches, so callers never need
    /// to materialize the full entity set and SQLite/PostgreSQL parameter limits
    /// remain independent of the total rollout size.
    ///
    /// # Errors
    ///
    /// Returns [`PersistedEntityError::PersistenceFailure`] for empty or invalid
    /// allocations, ordinal exhaustion, callback kind mismatches, and database
    /// failures. Other callback errors are preserved. Any error rolls back both
    /// entity rows and allocator high-water marks.
    pub fn create_entities_with_ordinals<'a, F>(
        &'a self,
        association: &'a AiotStorageAssociation,
        allocations: &'a [PersistedEntityOrdinalAllocation],
        mut build_entity: F,
    ) -> Result<Vec<PersistedEntityOrdinalRange>, PersistedEntityError>
    where
        F: FnMut(
                &[PersistedEntityOrdinalRange],
                usize,
                usize,
                i64,
            ) -> Result<PersistedEntityRecord, PersistedEntityError>
            + Send
            + 'a,
    {
        if allocations.is_empty() || allocations.iter().any(|allocation| allocation.count == 0) {
            return Err(PersistedEntityError::PersistenceFailure);
        }
        let association = association.clone();
        let allocations = allocations.to_vec();
        let result: Result<Vec<PersistedEntityOrdinalRange>, PersistedEntityTxError> =
            match &self.db {
                BlockingDevicePool::Sqlite(pool) => pool.run(async {
                    let mut tx = pool.pool().begin().await?;
                    let ranges = create_entities_in_transaction(
                        &mut DeviceDbTransaction::Sqlite(&mut tx),
                        SqlDialect::Sqlite,
                        &association,
                        &allocations,
                        &mut build_entity,
                    )
                    .await?;
                    tx.commit().await?;
                    Ok(ranges)
                }),
                BlockingDevicePool::Postgres(pool) => pool.run(async {
                    let mut tx = pool.pool().begin().await?;
                    let ranges = create_entities_in_transaction(
                        &mut DeviceDbTransaction::Postgres(&mut tx),
                        SqlDialect::Postgres,
                        &association,
                        &allocations,
                        &mut build_entity,
                    )
                    .await?;
                    tx.commit().await?;
                    Ok(ranges)
                }),
            };
        result.map_err(PersistedEntityTxError::into_repo)
    }

    pub fn upsert_entity(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        entity_key: &str,
        payload_json: &str,
    ) -> Result<(), PersistedEntityError> {
        let now = current_timestamp();
        let association = association.clone();
        let entity_kind = entity_kind.to_string();
        let entity_key = entity_key.to_string();
        let payload_json = payload_json.to_string();
        self.db
            .with_device_transaction(|mut tx, dialect| {
                Box::pin(async move {
                    let update_sql = adapt_placeholders_with_casts(
                        dialect,
                        "UPDATE iot_admin_entity
                         SET payload_json = ?1, updated_at = ?2, status = ?3
                         WHERE tenant_id = ?4 AND organization_id = ?5 AND entity_kind = ?6 AND entity_key = ?7",
                        &[(2, SqlCast::Timestamp)],
                    );
                    let updated = match &mut tx {
                        DeviceDbTransaction::Sqlite(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                                .bind(&payload_json)
                                .bind(&now)
                                .bind(ENTITY_STATUS_ACTIVE)
                                .bind(association.tenant_id)
                                .bind(association.organization_id)
                                .bind(&entity_kind)
                                .bind(&entity_key)
                                .execute(&mut **connection)
                                .await?
                                .rows_affected()
                        }
                        DeviceDbTransaction::Postgres(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                                .bind(&payload_json)
                                .bind(&now)
                                .bind(ENTITY_STATUS_ACTIVE)
                                .bind(association.tenant_id)
                                .bind(association.organization_id)
                                .bind(&entity_kind)
                                .bind(&entity_key)
                                .execute(&mut **connection)
                                .await?
                                .rows_affected()
                        }
                    };
                    if updated > 0 {
                        return Ok(());
                    }

                    let next_id = allocate_row_id(&mut tx, dialect, "iot_admin_entity").await?;
                    let uuid = sdkwork_utils_rust::uuid();
                    let insert_sql = adapt_placeholders_with_casts(
                        dialect,
                        "INSERT INTO iot_admin_entity (
                            id, uuid, tenant_id, organization_id, data_scope, entity_kind, entity_key,
                            payload_json, status, created_at, updated_at, version
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)",
                        &[(10, SqlCast::Timestamp), (11, SqlCast::Timestamp)],
                    );
                    match &mut tx {
                        DeviceDbTransaction::Sqlite(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
                                .bind(next_id)
                                .bind(&uuid)
                                .bind(association.tenant_id)
                                .bind(association.organization_id)
                                .bind(association.data_scope)
                                .bind(&entity_kind)
                                .bind(&entity_key)
                                .bind(&payload_json)
                                .bind(ENTITY_STATUS_ACTIVE)
                                .bind(&now)
                                .bind(&now)
                                .execute(&mut **connection)
                                .await?;
                        }
                        DeviceDbTransaction::Postgres(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
                                .bind(next_id)
                                .bind(&uuid)
                                .bind(association.tenant_id)
                                .bind(association.organization_id)
                                .bind(association.data_scope)
                                .bind(&entity_kind)
                                .bind(&entity_key)
                                .bind(&payload_json)
                                .bind(ENTITY_STATUS_ACTIVE)
                                .bind(&now)
                                .bind(&now)
                                .execute(&mut **connection)
                                .await?;
                        }
                    }
                    Ok(())
                })
            })
            .map_err(PersistedEntityTxError::into_repo)
    }

    /// Atomically replaces an entity whose JSON payload contains a numeric
    /// `revision`, optionally inserting additional entities in the same
    /// transaction.
    ///
    /// The update is compare-and-swap: it matches the exact payload read by the
    /// transaction, so a concurrent revision change makes the update affect zero
    /// rows. `expected_revision = None` retains last-writer-wins API semantics,
    /// but retries with the newly stored revision instead of losing monotonicity.
    /// Additional entities are insert-only; a duplicate rolls back the settings
    /// update rather than overwriting audit history.
    ///
    /// # Errors
    ///
    /// Returns [`PersistedEntityError::RevisionConflict`] for a stale expected
    /// revision and [`PersistedEntityError::PersistenceFailure`] for invalid
    /// payloads, duplicate additional entities, or database failures.
    pub fn compare_and_swap_entity<F, A>(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        entity_key: &str,
        expected_revision: Option<i64>,
        payload_for_revision: F,
        additional_entities_for_revision: A,
    ) -> Result<i64, PersistedEntityError>
    where
        F: Fn(i64) -> String + Send + Sync + 'static,
        A: Fn(i64) -> Vec<PersistedEntityRecord> + Send + Sync + 'static,
    {
        self.compare_and_swap_entity_with_twin_properties(PersistedEntityTwinSwapCommand {
            association,
            entity_kind,
            entity_key,
            expected_revision,
            payload_for_revision,
            additional_entities_for_revision,
            twin_properties_for_revision: |_| Vec::new(),
        })
    }

    /// Atomically compares and swaps an entity and publishes twin properties for
    /// the committed revision in the same database transaction.
    ///
    /// # Errors
    ///
    /// Returns [`PersistedEntityError::RevisionConflict`] for a stale expected
    /// revision and [`PersistedEntityError::PersistenceFailure`] for invalid
    /// payloads, duplicate additional entities, twin write failures, or database
    /// failures.
    pub fn compare_and_swap_entity_with_twin_properties<F, A, T>(
        &self,
        command: PersistedEntityTwinSwapCommand<'_, F, A, T>,
    ) -> Result<i64, PersistedEntityError>
    where
        F: Fn(i64) -> String + Send + Sync + 'static,
        A: Fn(i64) -> Vec<PersistedEntityRecord> + Send + Sync + 'static,
        T: Fn(i64) -> Vec<AiotTwinPropertyUpsertCommand> + Send + Sync + 'static,
    {
        const MAX_COMPARE_AND_SWAP_ATTEMPTS: usize = 64;
        let PersistedEntityTwinSwapCommand {
            association,
            entity_kind,
            entity_key,
            expected_revision,
            payload_for_revision,
            additional_entities_for_revision,
            twin_properties_for_revision,
        } = command;
        let association = association.clone();
        let entity_kind = entity_kind.to_string();
        let entity_key = entity_key.to_string();
        let payload_for_revision = Arc::new(payload_for_revision);
        let additional_entities_for_revision = Arc::new(additional_entities_for_revision);
        let twin_properties_for_revision = Arc::new(twin_properties_for_revision);

        for _ in 0..MAX_COMPARE_AND_SWAP_ATTEMPTS {
            let association = association.clone();
            let entity_kind = entity_kind.clone();
            let entity_key = entity_key.clone();
            let payload_for_revision = Arc::clone(&payload_for_revision);
            let additional_entities_for_revision = Arc::clone(&additional_entities_for_revision);
            let twin_properties_for_revision = Arc::clone(&twin_properties_for_revision);
            let result = self.db.with_device_transaction(move |mut tx, dialect| {
                Box::pin(async move {
                    let select_sql = adapt_sqlite_placeholders(
                        dialect,
                        "SELECT payload_json, status
                         FROM iot_admin_entity
                         WHERE tenant_id = ?1 AND organization_id = ?2 AND entity_kind = ?3 AND entity_key = ?4",
                    );
                    let current: Option<(String, i32)> = match &mut tx {
                        DeviceDbTransaction::Sqlite(connection) => {
                            let row = sqlx::query(sqlx::AssertSqlSafe(select_sql.as_str()))
                                .bind(association.tenant_id)
                                .bind(association.organization_id)
                                .bind(&entity_kind)
                                .bind(&entity_key)
                                .fetch_optional(&mut **connection)
                                .await?;
                            row.map(|row| {
                                Ok::<(String, i32), sqlx::Error>((
                                    row.try_get("payload_json")?,
                                    row.try_get("status")?,
                                ))
                            })
                            .transpose()?
                        }
                        DeviceDbTransaction::Postgres(connection) => {
                            let row = sqlx::query(sqlx::AssertSqlSafe(select_sql.as_str()))
                                .bind(association.tenant_id)
                                .bind(association.organization_id)
                                .bind(&entity_kind)
                                .bind(&entity_key)
                                .fetch_optional(&mut **connection)
                                .await?;
                            row.map(|row| {
                                Ok::<(String, i32), sqlx::Error>((
                                    row.try_get("payload_json")?,
                                    row.try_get("status")?,
                                ))
                            })
                            .transpose()?
                        }
                    };

                    let current_revision = match &current {
                        Some((payload_json, status)) if *status == ENTITY_STATUS_ACTIVE => {
                            payload_revision(payload_json)?
                        }
                        Some(_) => 0,
                        None => 0,
                    };
                    if let Some(expected) = expected_revision {
                        if expected != current_revision {
                            return Ok(Err(PersistedEntityError::RevisionConflict {
                                expected,
                                actual: current_revision,
                            }));
                        }
                    }
                    let next_revision = current_revision.saturating_add(1);
                    let payload_json = payload_for_revision(next_revision);
                    let now = current_timestamp();

                    if let Some((current_payload_json, current_status)) = &current {
                        let update_sql = adapt_placeholders_with_casts(
                            dialect,
                            "UPDATE iot_admin_entity
                             SET payload_json = ?1, updated_at = ?2, status = ?3
                             WHERE tenant_id = ?4 AND organization_id = ?5 AND entity_kind = ?6
                               AND entity_key = ?7 AND payload_json = ?8 AND status = ?9",
                            &[(2, SqlCast::Timestamp)],
                        );
                        let updated = match &mut tx {
                            DeviceDbTransaction::Sqlite(connection) => {
                                sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                                    .bind(&payload_json)
                                    .bind(&now)
                                    .bind(ENTITY_STATUS_ACTIVE)
                                    .bind(association.tenant_id)
                                    .bind(association.organization_id)
                                    .bind(&entity_kind)
                                    .bind(&entity_key)
                                    .bind(current_payload_json)
                                    .bind(current_status)
                                    .execute(&mut **connection)
                                    .await?
                                    .rows_affected()
                            }
                            DeviceDbTransaction::Postgres(connection) => {
                                sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                                    .bind(&payload_json)
                                    .bind(&now)
                                    .bind(ENTITY_STATUS_ACTIVE)
                                    .bind(association.tenant_id)
                                    .bind(association.organization_id)
                                    .bind(&entity_kind)
                                    .bind(&entity_key)
                                    .bind(current_payload_json)
                                    .bind(current_status)
                                    .execute(&mut **connection)
                                    .await?
                                    .rows_affected()
                            }
                        };
                        if updated != 1 {
                            return Ok(Err(PersistedEntityError::PersistenceFailure));
                        }
                    } else {
                        let inserted = insert_entity_if_absent(
                            &mut tx,
                            dialect,
                            &association,
                            &entity_kind,
                            &entity_key,
                            &payload_json,
                            &now,
                        )
                        .await?;
                        if !inserted {
                            return Ok(Err(PersistedEntityError::PersistenceFailure));
                        }
                    }

                    for entity in additional_entities_for_revision(next_revision) {
                        let inserted = insert_entity_if_absent(
                            &mut tx,
                            dialect,
                            &association,
                            &entity.entity_kind,
                            &entity.entity_key,
                            &entity.payload_json,
                            &now,
                        )
                        .await?;
                        if !inserted {
                            return Err(PersistedEntityTxError::Repo(
                                PersistedEntityError::Duplicate,
                            ));
                        }
                    }
                    for command in twin_properties_for_revision(next_revision) {
                        crate::device_repository::upsert_twin_property_in_transaction(
                            &mut tx,
                            dialect,
                            command,
                        )
                        .await
                        .map_err(|_| {
                            PersistedEntityTxError::Repo(PersistedEntityError::PersistenceFailure)
                        })?;
                    }
                    Ok(Ok(next_revision))
                })
            });
            match result {
                Ok(Err(PersistedEntityError::PersistenceFailure)) => continue,
                Ok(Err(error)) => return Err(error),
                Ok(Ok(revision)) => return Ok(revision),
                Err(PersistedEntityTxError::Repo(error)) => return Err(error),
                Err(PersistedEntityTxError::Sql(_)) => continue,
            }
        }
        Err(PersistedEntityError::PersistenceFailure)
    }

    pub fn get_entity(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        entity_key: &str,
    ) -> Result<Option<PersistedEntityRecord>, PersistedEntityError> {
        let association = association.clone();
        let entity_kind = entity_kind.to_string();
        let entity_key = entity_key.to_string();
        self.db
            .run_owned(|pool| async move {
                let dialect = pool.dialect();
            let sql = adapt_sqlite_placeholders(
                dialect,
                "SELECT entity_kind, entity_key, payload_json
                 FROM iot_admin_entity
                 WHERE tenant_id = ?1 AND organization_id = ?2 AND entity_kind = ?3 AND entity_key = ?4 AND status = ?5",
            );
            match pool.engine() {
                DeviceDatabaseEngine::Sqlite => {
                    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                        .bind(association.tenant_id)
                        .bind(association.organization_id)
                        .bind(&entity_kind)
                        .bind(&entity_key)
                        .bind(ENTITY_STATUS_ACTIVE)
                        .fetch_optional(pool.sqlite_pool().expect("sqlite pool"))
                        .await?;
                    row.as_ref().map(row_to_entity_record).transpose()
                }
                DeviceDatabaseEngine::Postgres => {
                    let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                        .bind(association.tenant_id)
                        .bind(association.organization_id)
                        .bind(&entity_kind)
                        .bind(&entity_key)
                        .bind(ENTITY_STATUS_ACTIVE)
                        .fetch_optional(pool.postgres_pool().expect("postgres pool"))
                        .await?;
                    row.as_ref()
                        .map(row_to_entity_record_postgres)
                        .transpose()
                }
            }
        })
        .map_err(|_| PersistedEntityError::PersistenceFailure)
    }

    pub fn list_entities_page(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        params: OffsetListPageParams,
    ) -> Result<AiotOffsetListResult<PersistedEntityRecord>, PersistedEntityError> {
        self.list_entities_page_with_status_filter(association, entity_kind, None, params)
    }

    pub fn list_entities_page_with_status_filter(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        status_filter: Option<PersistedEntityStatusFilter>,
        params: OffsetListPageParams,
    ) -> Result<AiotOffsetListResult<PersistedEntityRecord>, PersistedEntityError> {
        let association = association.clone();
        let entity_kind = entity_kind.to_string();
        let limit = params.page_size.max(1);
        let offset = params.offset.max(0);
        self.db
            .run_owned(|pool| async move {
                let dialect = pool.dialect();
                let status_expression = match dialect {
                    SqlDialect::Sqlite => "lower(trim(json_extract(payload_json, '$.status')))",
                    SqlDialect::Postgres => "lower(trim(payload_json::jsonb ->> 'status'))",
                };
                let mut status_values = Vec::new();
                let status_placeholders = |count: usize| {
                    (5..5 + count)
                        .map(|index| format!("?{index}"))
                        .collect::<Vec<_>>()
                        .join(",")
                };
                let status_predicate = match status_filter.as_ref() {
                    Some(PersistedEntityStatusFilter::Include(values)) => {
                        status_values = values.clone();
                        if status_values.is_empty() {
                            return Ok(AiotOffsetListResult { items: Vec::new(), total: 0 });
                        }
                        format!("AND {status_expression} IN ({})", status_placeholders(status_values.len()))
                    }
                    Some(PersistedEntityStatusFilter::Exclude(values)) if values.is_empty() => String::new(),
                    Some(PersistedEntityStatusFilter::Exclude(values)) => {
                        status_values = values.clone();
                        format!(
                            "AND COALESCE({status_expression}, '') NOT IN ({})",
                            status_placeholders(values.len())
                        )
                    }
                    None => String::new(),
                };
                for value in &mut status_values {
                    *value = value.trim().to_lowercase();
                }
                let count_sql = adapt_sqlite_placeholders(
                    dialect,
                    &format!(
                        "SELECT COUNT(1) FROM iot_admin_entity
                         WHERE tenant_id = ?1 AND organization_id = ?2 AND entity_kind = ?3 AND status = ?4
                         {status_predicate}"
                    ),
                );
                let list_sql = adapt_sqlite_placeholders(
                    dialect,
                    &format!(
                        "SELECT entity_kind, entity_key, payload_json
                         FROM iot_admin_entity
                         WHERE tenant_id = ?1 AND organization_id = ?2 AND entity_kind = ?3 AND status = ?4
                         {status_predicate}
                         ORDER BY id ASC
                         LIMIT ?{} OFFSET ?{}",
                    5 + status_values.len(),
                    6 + status_values.len()
                    ),
                );
                match pool.engine() {
                    DeviceDatabaseEngine::Sqlite => {
                        let mut count_query = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(ENTITY_STATUS_ACTIVE);
                        for value in &status_values {
                            count_query = count_query.bind(value);
                        }
                        let total: i64 = count_query
                            .fetch_one(pool.sqlite_pool().expect("sqlite pool"))
                            .await?;
                        let mut list_query = sqlx::query(sqlx::AssertSqlSafe(list_sql.as_str()))
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(ENTITY_STATUS_ACTIVE);
                        for value in &status_values {
                            list_query = list_query.bind(value);
                        }
                        let list_query = list_query.bind(limit).bind(offset);
                        let rows = list_query
                            .fetch_all(pool.sqlite_pool().expect("sqlite pool"))
                            .await?;
                        let items = rows.iter().map(row_to_entity_record).collect::<Result<Vec<_>, _>>()?;
                        Ok::<AiotOffsetListResult<PersistedEntityRecord>, sqlx::Error>(
                            AiotOffsetListResult { items, total },
                        )
                    }
                    DeviceDatabaseEngine::Postgres => {
                        let mut count_query = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql.as_str()))
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(ENTITY_STATUS_ACTIVE);
                        for value in &status_values {
                            count_query = count_query.bind(value);
                        }
                        let total: i64 = count_query
                            .fetch_one(pool.postgres_pool().expect("postgres pool"))
                            .await?;
                        let mut list_query = sqlx::query(sqlx::AssertSqlSafe(list_sql.as_str()))
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(ENTITY_STATUS_ACTIVE);
                        for value in &status_values {
                            list_query = list_query.bind(value);
                        }
                        let list_query = list_query.bind(limit).bind(offset);
                        let rows = list_query
                            .fetch_all(pool.postgres_pool().expect("postgres pool"))
                            .await?;
                        let items = rows.iter().map(row_to_entity_record_postgres).collect::<Result<Vec<_>, _>>()?;
                        Ok::<AiotOffsetListResult<PersistedEntityRecord>, sqlx::Error>(
                            AiotOffsetListResult { items, total },
                        )
                    }
                }
            })
            .map_err(|_: sqlx::Error| PersistedEntityError::PersistenceFailure)
    }

    /// Lists entities whose keys share a prefix without scanning unrelated keys.
    pub fn list_entities_by_key_prefix_page(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        key_prefix: &str,
        params: OffsetListPageParams,
    ) -> Result<AiotOffsetListResult<PersistedEntityRecord>, PersistedEntityError> {
        let association = association.clone();
        let entity_kind = entity_kind.to_string();
        let key_prefix = key_prefix.to_string();
        let upper_bound = entity_key_prefix_upper_bound(&key_prefix);
        let limit = params.page_size.max(1);
        let offset = params.offset.max(0);
        self.db
            .run_owned(|pool| async move {
                let dialect = pool.dialect();
                let (range_predicate, limit_parameter, offset_parameter) =
                    if upper_bound.is_some() {
                        ("AND entity_key >= ?5 AND entity_key < ?6", "?7", "?8")
                    } else {
                        ("AND entity_key >= ?5", "?6", "?7")
                    };
                let count_sql = adapt_sqlite_placeholders(
                    dialect,
                    &format!(
                        "SELECT COUNT(1) FROM iot_admin_entity
                         WHERE tenant_id = ?1 AND organization_id = ?2 AND entity_kind = ?3 AND status = ?4
                         {range_predicate}"
                    ),
                );
                let list_sql = adapt_sqlite_placeholders(
                    dialect,
                    &format!(
                        "SELECT entity_kind, entity_key, payload_json
                         FROM iot_admin_entity
                         WHERE tenant_id = ?1 AND organization_id = ?2 AND entity_kind = ?3 AND status = ?4
                         {range_predicate}
                         ORDER BY entity_key DESC
                         LIMIT {limit_parameter} OFFSET {offset_parameter}"
                    ),
                );
                match pool.engine() {
                    DeviceDatabaseEngine::Sqlite => {
                        let mut count_query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(
                            count_sql.as_str(),
                        ))
                        .bind(association.tenant_id)
                        .bind(association.organization_id)
                        .bind(&entity_kind)
                        .bind(ENTITY_STATUS_ACTIVE)
                        .bind(&key_prefix);
                        if let Some(upper_bound) = &upper_bound {
                            count_query = count_query.bind(upper_bound);
                        }
                        let total = count_query
                            .fetch_one(pool.sqlite_pool().expect("sqlite pool"))
                            .await?;
                        let mut list_query = sqlx::query(sqlx::AssertSqlSafe(list_sql.as_str()))
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(ENTITY_STATUS_ACTIVE)
                            .bind(&key_prefix);
                        if let Some(upper_bound) = &upper_bound {
                            list_query = list_query.bind(upper_bound);
                        }
                        let rows = list_query
                            .bind(limit)
                            .bind(offset)
                            .fetch_all(pool.sqlite_pool().expect("sqlite pool"))
                            .await?;
                        Ok::<AiotOffsetListResult<PersistedEntityRecord>, sqlx::Error>(
                            AiotOffsetListResult {
                                items: rows
                                    .iter()
                                    .map(row_to_entity_record)
                                    .collect::<Result<Vec<_>, _>>()?,
                                total,
                            },
                        )
                    }
                    DeviceDatabaseEngine::Postgres => {
                        let mut count_query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(
                            count_sql.as_str(),
                        ))
                        .bind(association.tenant_id)
                        .bind(association.organization_id)
                        .bind(&entity_kind)
                        .bind(ENTITY_STATUS_ACTIVE)
                        .bind(&key_prefix);
                        if let Some(upper_bound) = &upper_bound {
                            count_query = count_query.bind(upper_bound);
                        }
                        let total = count_query
                            .fetch_one(pool.postgres_pool().expect("postgres pool"))
                            .await?;
                        let mut list_query = sqlx::query(sqlx::AssertSqlSafe(list_sql.as_str()))
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(ENTITY_STATUS_ACTIVE)
                            .bind(&key_prefix);
                        if let Some(upper_bound) = &upper_bound {
                            list_query = list_query.bind(upper_bound);
                        }
                        let rows = list_query
                            .bind(limit)
                            .bind(offset)
                            .fetch_all(pool.postgres_pool().expect("postgres pool"))
                            .await?;
                        Ok::<AiotOffsetListResult<PersistedEntityRecord>, sqlx::Error>(
                            AiotOffsetListResult {
                                items: rows
                                    .iter()
                                    .map(row_to_entity_record_postgres)
                                    .collect::<Result<Vec<_>, _>>()?,
                                total,
                            },
                        )
                    }
                }
            })
            .map_err(|_: sqlx::Error| PersistedEntityError::PersistenceFailure)
    }

    /// Soft-deletes exact keys or key ranges atomically.
    pub fn delete_entities(
        &self,
        association: &AiotStorageAssociation,
        deletions: &[PersistedEntityDeletion],
    ) -> Result<(), PersistedEntityError> {
        let now = current_timestamp();
        let association = association.clone();
        let deletions = deletions.to_vec();
        self.db
            .with_device_transaction(move |mut tx, dialect| {
                Box::pin(async move {
                    delete_entities_in_transaction(&mut tx, dialect, &association, &deletions, &now)
                        .await
                })
            })
            .map_err(|_: sqlx::Error| PersistedEntityError::PersistenceFailure)
    }

    pub fn delete_entity(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        entity_key: &str,
    ) -> Result<(), PersistedEntityError> {
        let now = current_timestamp();
        let association = association.clone();
        let entity_kind = entity_kind.to_string();
        let entity_key = entity_key.to_string();
        let updated = self
            .db
            .run_owned(|pool| async move {
                let dialect = pool.dialect();
                let sql = adapt_placeholders_with_casts(
                    dialect,
                    "UPDATE iot_admin_entity
                     SET status = 0, updated_at = ?1
                     WHERE tenant_id = ?2 AND organization_id = ?3 AND entity_kind = ?4 AND entity_key = ?5 AND status = ?6",
                    &[(1, SqlCast::Timestamp)],
                );
                let updated: u64 = match pool.engine() {
                    DeviceDatabaseEngine::Sqlite => {
                        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                            .bind(&now)
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(&entity_key)
                            .bind(ENTITY_STATUS_ACTIVE)
                            .execute(pool.sqlite_pool().expect("sqlite pool"))
                            .await?
                            .rows_affected()
                    }
                    DeviceDatabaseEngine::Postgres => {
                        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                            .bind(&now)
                            .bind(association.tenant_id)
                            .bind(association.organization_id)
                            .bind(&entity_kind)
                            .bind(&entity_key)
                            .bind(ENTITY_STATUS_ACTIVE)
                            .execute(pool.postgres_pool().expect("postgres pool"))
                            .await?
                            .rows_affected()
                    }
                };
                Ok::<u64, sqlx::Error>(updated)
            })
            .map_err(|_: sqlx::Error| PersistedEntityError::PersistenceFailure)?;
        if updated == 0 {
            return Err(PersistedEntityError::NotFound);
        }
        Ok(())
    }
}

pub(crate) async fn delete_entities_in_transaction(
    tx: &mut DeviceDbTransaction<'_>,
    dialect: crate::SqlDialect,
    association: &AiotStorageAssociation,
    deletions: &[PersistedEntityDeletion],
    now: &str,
) -> Result<(), sqlx::Error> {
    for deletion in deletions {
        let (entity_kind, key, upper_bound) = match deletion {
            PersistedEntityDeletion::ExactKey {
                entity_kind,
                entity_key,
            } => (entity_kind, entity_key, None),
            PersistedEntityDeletion::KeyPrefix {
                entity_kind,
                key_prefix,
            } => (
                entity_kind,
                key_prefix,
                entity_key_prefix_upper_bound(key_prefix),
            ),
        };
        let (predicate, has_upper_bound) = match deletion {
            PersistedEntityDeletion::ExactKey { .. } => ("entity_key = ?5", false),
            PersistedEntityDeletion::KeyPrefix { .. } => {
                if upper_bound.is_some() {
                    ("entity_key >= ?5 AND entity_key < ?6", true)
                } else {
                    ("entity_key >= ?5", false)
                }
            }
        };
        let status_parameter = if has_upper_bound { "?7" } else { "?6" };
        let sql = adapt_placeholders_with_casts(
            dialect,
            &format!(
                "UPDATE iot_admin_entity
                 SET status = 0, updated_at = ?1
                 WHERE tenant_id = ?2 AND organization_id = ?3 AND entity_kind = ?4
                 AND {predicate} AND status = {status_parameter}"
            ),
            &[(1, SqlCast::Timestamp)],
        );
        match tx {
            DeviceDbTransaction::Sqlite(connection) => {
                let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(now)
                    .bind(association.tenant_id)
                    .bind(association.organization_id)
                    .bind(entity_kind)
                    .bind(key);
                if let Some(upper_bound) = &upper_bound {
                    query = query.bind(upper_bound);
                }
                query
                    .bind(ENTITY_STATUS_ACTIVE)
                    .execute(&mut **connection)
                    .await?;
            }
            DeviceDbTransaction::Postgres(connection) => {
                let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(now)
                    .bind(association.tenant_id)
                    .bind(association.organization_id)
                    .bind(entity_kind)
                    .bind(key);
                if let Some(upper_bound) = &upper_bound {
                    query = query.bind(upper_bound);
                }
                query
                    .bind(ENTITY_STATUS_ACTIVE)
                    .execute(&mut **connection)
                    .await?;
            }
        }
    }
    Ok(())
}

async fn insert_entity_if_absent(
    tx: &mut DeviceDbTransaction<'_>,
    dialect: crate::SqlDialect,
    association: &AiotStorageAssociation,
    entity_kind: &str,
    entity_key: &str,
    payload_json: &str,
    now: &str,
) -> Result<bool, sqlx::Error> {
    let next_id = allocate_row_id(tx, dialect, "iot_admin_entity").await?;
    let uuid = sdkwork_utils_rust::uuid();
    let insert_sql = adapt_placeholders_with_casts(
        dialect,
        "INSERT INTO iot_admin_entity (
            id, uuid, tenant_id, organization_id, data_scope, entity_kind, entity_key,
            payload_json, status, created_at, updated_at, version
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)
        ON CONFLICT (tenant_id, organization_id, entity_kind, entity_key) DO NOTHING",
        &[(10, SqlCast::Timestamp), (11, SqlCast::Timestamp)],
    );
    let inserted = match tx {
        DeviceDbTransaction::Sqlite(connection) => {
            sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
                .bind(next_id)
                .bind(&uuid)
                .bind(association.tenant_id)
                .bind(association.organization_id)
                .bind(association.data_scope)
                .bind(entity_kind)
                .bind(entity_key)
                .bind(payload_json)
                .bind(ENTITY_STATUS_ACTIVE)
                .bind(now)
                .bind(now)
                .execute(&mut **connection)
                .await?
                .rows_affected()
        }
        DeviceDbTransaction::Postgres(connection) => {
            sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()))
                .bind(next_id)
                .bind(&uuid)
                .bind(association.tenant_id)
                .bind(association.organization_id)
                .bind(association.data_scope)
                .bind(entity_kind)
                .bind(entity_key)
                .bind(payload_json)
                .bind(ENTITY_STATUS_ACTIVE)
                .bind(now)
                .bind(now)
                .execute(&mut **connection)
                .await?
                .rows_affected()
        }
    };
    Ok(inserted == 1)
}

fn payload_revision(payload_json: &str) -> Result<i64, sqlx::Error> {
    let value: serde_json::Value = serde_json::from_str(payload_json)
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    value
        .get("revision")
        .and_then(serde_json::Value::as_i64)
        .ok_or_else(|| {
            sqlx::Error::Protocol("entity payload revision must be a JSON integer".to_string())
        })
}

fn entity_key_prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars = prefix.chars().collect::<Vec<_>>();
    let last = chars.last_mut()?;
    if *last == char::MAX {
        chars.pop();
        entity_key_prefix_upper_bound(&chars.into_iter().collect::<String>())
    } else {
        *last = char::from_u32(u32::from(*last) + 1)?;
        Some(chars.into_iter().collect())
    }
}

fn row_to_entity_record(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<PersistedEntityRecord, sqlx::Error> {
    Ok(PersistedEntityRecord {
        entity_kind: row.try_get("entity_kind")?,
        entity_key: row.try_get("entity_key")?,
        payload_json: row.try_get("payload_json")?,
    })
}

fn row_to_entity_record_postgres(
    row: &sqlx::postgres::PgRow,
) -> Result<PersistedEntityRecord, sqlx::Error> {
    Ok(PersistedEntityRecord {
        entity_kind: row.try_get("entity_kind")?,
        entity_key: row.try_get("entity_key")?,
        payload_json: row.try_get("payload_json")?,
    })
}

/// ISO-8601 UTC timestamp for the `iot_admin_entity` lifecycle columns.
///
/// `created_at` / `updated_at` are `timestamp without time zone` on Postgres.
/// An epoch-second string is only valid for SQLite's text affinity; Postgres
/// rejects it with `date/time field value out of range`, which rolled back
/// every catalog entity write and left the product catalog permanently empty.
fn current_timestamp() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_literal_is_postgres_parseable() {
        let timestamp = current_timestamp();
        assert_eq!(
            timestamp.len(),
            20,
            "timestamp must be YYYY-MM-DDTHH:MM:SSZ, got {timestamp}"
        );
        assert!(
            timestamp.ends_with('Z'),
            "timestamp must be UTC: {timestamp}"
        );
        assert_eq!(&timestamp[4..5], "-");
        assert_eq!(&timestamp[7..8], "-");
        assert_eq!(&timestamp[10..11], "T");
        assert!(
            timestamp[..4].parse::<u16>().is_ok_and(|year| year >= 2024),
            "timestamp must start with a four-digit year: {timestamp}"
        );
    }

    #[test]
    fn in_memory_repositories_are_isolated() {
        let first = PersistedEntityRepository::new_in_memory().expect("first store");
        let second = PersistedEntityRepository::new_in_memory().expect("second store");
        let association = AiotStorageAssociation::tenant_org(10, 0);
        first
            .upsert_entity(&association, "settings", "dev-1", r#"{"revision":1}"#)
            .expect("write first store");
        assert!(second
            .get_entity(&association, "settings", "dev-1")
            .expect("settings query")
            .is_none());
    }

    #[test]
    fn key_prefix_page_is_scoped_ordered_and_bounded() {
        let store = PersistedEntityRepository::new_in_memory().expect("entity store");
        let association = AiotStorageAssociation::tenant_org(15, 0);
        for (key, revision) in [
            ("dev-1:00000000000000000001", 1),
            ("dev-1:00000000000000000002", 2),
            ("dev-1:00000000000000000003", 3),
            ("dev-1-extra:00000000000000000004", 4),
        ] {
            store
                .upsert_entity(
                    &association,
                    "settings_history",
                    key,
                    &format!(r#"{{"revision":{revision}}}"#),
                )
                .expect("seed history");
        }
        store
            .upsert_entity(
                &AiotStorageAssociation::tenant_org(16, 0),
                "settings_history",
                "dev-1:00000000000000000005",
                r#"{"revision":5}"#,
            )
            .expect("seed other tenant");

        let params = OffsetListPageParams::parse(Some(2), Some(1));
        let page = store
            .list_entities_by_key_prefix_page(&association, "settings_history", "dev-1:", params)
            .expect("read scoped page");
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].entity_key, "dev-1:00000000000000000002");
    }

    #[test]
    fn status_filtered_pages_apply_filters_before_offset_and_total() {
        let store = PersistedEntityRepository::new_in_memory().expect("entity store");
        let association = AiotStorageAssociation::tenant_org(18, 0);
        store
            .create_entities_with_ordinals(
                &association,
                &[PersistedEntityOrdinalAllocation {
                    entity_kind: "product".to_string(),
                    count: 2005,
                }],
                |_, _, index, _| {
                    let status = if index % 2 == 0 { "archived" } else { "active" };
                    Ok(PersistedEntityRecord {
                        entity_kind: "product".to_string(),
                        entity_key: format!("product-{index:04}"),
                        payload_json: format!(r#"{{"status":"{status}"}}"#),
                    })
                },
            )
            .expect("seed product catalog");

        let unfiltered_page = store
            .list_entities_page_with_status_filter(
                &association,
                "product",
                None,
                OffsetListPageParams::parse(Some(10), Some(200)),
            )
            .expect("unfiltered product page");
        assert_eq!(unfiltered_page.total, 2005);
        assert_eq!(unfiltered_page.items.len(), 200);

        let active_page = store
            .list_entities_page_with_status_filter(
                &association,
                "product",
                Some(PersistedEntityStatusFilter::Exclude(vec![
                    "archived".to_string()
                ])),
                OffsetListPageParams::parse(Some(6), Some(200)),
            )
            .expect("active product page");
        assert_eq!(active_page.total, 1002);
        assert_eq!(active_page.items.len(), 2);
        assert!(active_page.items.iter().all(|entity| {
            serde_json::from_str::<serde_json::Value>(&entity.payload_json)
                .expect("valid product payload")["status"]
                == "active"
        }));

        let archived_last_page = store
            .list_entities_page_with_status_filter(
                &association,
                "product",
                Some(PersistedEntityStatusFilter::Include(vec![
                    "ARCHIVED".to_string()
                ])),
                OffsetListPageParams::parse(Some(6), Some(200)),
            )
            .expect("archived product page");
        assert_eq!(archived_last_page.total, 1003);
        assert_eq!(archived_last_page.items.len(), 3);
    }

    #[test]
    fn status_filter_fails_closed_for_malformed_json() {
        let store = PersistedEntityRepository::new_in_memory().expect("entity store");
        let association = AiotStorageAssociation::tenant_org(19, 0);
        store
            .upsert_entity(&association, "product", "broken", "{")
            .expect("seed malformed payload");
        let result = store.list_entities_page_with_status_filter(
            &association,
            "product",
            Some(PersistedEntityStatusFilter::Exclude(vec![
                "archived".to_string()
            ])),
            OffsetListPageParams::parse(Some(1), Some(20)),
        );
        assert_eq!(result, Err(PersistedEntityError::PersistenceFailure));
    }

    #[test]
    fn bulk_entity_deletion_is_prefix_scoped_and_transactional() {
        let store = PersistedEntityRepository::new_in_memory().expect("entity store");
        let association = AiotStorageAssociation::tenant_org(17, 0);
        store
            .upsert_entity(&association, "settings", "dev-1", r#"{"revision":2}"#)
            .expect("seed settings");
        for key in [
            "dev-1:00000000000000000001",
            "dev-1:00000000000000000002",
            "dev-1-extra:00000000000000000003",
        ] {
            store
                .upsert_entity(&association, "settings_history", key, r#"{"revision":1}"#)
                .expect("seed history");
        }
        store
            .blocking_pool()
            .run_owned(|pool| async move {
                sqlx::query(
                    "CREATE TRIGGER fail_settings_history_delete
                     BEFORE UPDATE ON iot_admin_entity
                     WHEN OLD.entity_kind = 'settings_history' AND NEW.status = 0
                     BEGIN SELECT RAISE(ABORT, 'forced history delete failure'); END",
                )
                .execute(pool.sqlite_pool().expect("sqlite pool"))
                .await?;
                Ok::<(), sqlx::Error>(())
            })
            .expect("install delete failure trigger");
        let deletions = [
            PersistedEntityDeletion::KeyPrefix {
                entity_kind: "settings_history".to_string(),
                key_prefix: "dev-1:".to_string(),
            },
            PersistedEntityDeletion::ExactKey {
                entity_kind: "settings".to_string(),
                entity_key: "dev-1".to_string(),
            },
        ];
        assert_eq!(
            store.delete_entities(&association, &deletions),
            Err(PersistedEntityError::PersistenceFailure)
        );
        assert!(store
            .get_entity(&association, "settings", "dev-1")
            .expect("settings query")
            .is_some());
        assert!(store
            .get_entity(
                &association,
                "settings_history",
                "dev-1:00000000000000000001"
            )
            .expect("history query")
            .is_some());

        store
            .blocking_pool()
            .run_owned(|pool| async move {
                sqlx::query("DROP TRIGGER fail_settings_history_delete")
                    .execute(pool.sqlite_pool().expect("sqlite pool"))
                    .await?;
                Ok::<(), sqlx::Error>(())
            })
            .expect("remove delete failure trigger");
        store
            .delete_entities(&association, &deletions)
            .expect("delete settings and history");
        assert!(store
            .get_entity(&association, "settings", "dev-1")
            .expect("settings query")
            .is_none());
        assert!(store
            .get_entity(
                &association,
                "settings_history",
                "dev-1:00000000000000000001"
            )
            .expect("history query")
            .is_none());
        assert!(store
            .get_entity(
                &association,
                "settings_history",
                "dev-1-extra:00000000000000000003"
            )
            .expect("history query")
            .is_some());
    }

    #[test]
    fn compare_and_swap_serializes_revisions_across_repository_handles() {
        let uri = format!(
            "file:sdkwork-entity-cas-{}?mode=memory&cache=shared",
            sdkwork_utils_rust::uuid()
        );
        let first = PersistedEntityRepository::open(&uri).expect("first store");
        let second = PersistedEntityRepository::open(&uri).expect("second store");
        let association = AiotStorageAssociation::tenant_org(11, 0);
        let barrier = std::sync::Barrier::new(2);
        let payload = |revision| format!(r#"{{"revision":{revision}}}"#);

        let mut outcomes = Vec::new();
        let association = &association;
        std::thread::scope(|scope| {
            let first = &first;
            let second = &second;
            let barrier = &barrier;
            let one = scope.spawn(move || {
                barrier.wait();
                first.compare_and_swap_entity(
                    association,
                    "settings",
                    "dev-1",
                    Some(0),
                    payload,
                    |_| Vec::new(),
                )
            });
            let two = scope.spawn(move || {
                barrier.wait();
                second.compare_and_swap_entity(
                    association,
                    "settings",
                    "dev-1",
                    Some(0),
                    payload,
                    |_| Vec::new(),
                )
            });
            outcomes.push(one.join().expect("first thread"));
            outcomes.push(two.join().expect("second thread"));
        });
        assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
        assert!(
            outcomes.iter().any(|outcome| {
                matches!(
                    outcome,
                    Err(PersistedEntityError::RevisionConflict {
                        expected: 0,
                        actual: 1
                    })
                )
            }),
            "{outcomes:?}"
        );
    }

    #[test]
    fn compare_and_swap_publishes_twin_properties_with_the_committed_revision() {
        use sdkwork_aiot_storage::AiotDeviceTwinRepository;

        let store = PersistedEntityRepository::new_in_memory().expect("entity store");
        let twin_repository = crate::device_repository::SqlxDeviceRepository::from_blocking_pool(
            store.blocking_pool(),
        )
        .expect("twin repository");
        let association = AiotStorageAssociation::tenant_org(13, 0);
        let twin_association = association.clone();
        let revision = store
            .compare_and_swap_entity_with_twin_properties(super::PersistedEntityTwinSwapCommand {
                association: &association,
                entity_kind: "settings",
                entity_key: "dev-1",
                expected_revision: Some(0),
                payload_for_revision: |revision| format!(r#"{{"revision":{revision}}}"#),
                additional_entities_for_revision: |_| Vec::new(),
                twin_properties_for_revision: move |revision: i64| {
                    vec![AiotTwinPropertyUpsertCommand::new(
                        twin_association.clone(),
                        "dev-1",
                        "settingsRevision",
                    )
                    .with_desired_value_json(revision.to_string())]
                },
            })
            .expect("atomic settings and twin write");
        let snapshot = twin_repository
            .get_twin_snapshot(&association, "dev-1")
            .expect("read twin");
        assert_eq!(
            snapshot.desired.get("settingsRevision"),
            Some(&revision.to_string())
        );
    }

    #[test]
    fn compare_and_swap_rolls_back_settings_and_history_when_twin_write_fails() {
        let store = PersistedEntityRepository::new_in_memory().expect("entity store");
        let association = AiotStorageAssociation::tenant_org(14, 0);
        store
            .blocking_pool()
            .run_owned(|pool| async move {
                sqlx::query(
                    "CREATE TRIGGER fail_settings_twin
                     BEFORE INSERT ON iot_device_twin_property
                     BEGIN SELECT RAISE(ABORT, 'forced twin failure'); END",
                )
                .execute(pool.sqlite_pool().expect("sqlite pool"))
                .await?;
                Ok::<(), sqlx::Error>(())
            })
            .expect("install twin failure trigger");
        let twin_association = association.clone();
        let result = store.compare_and_swap_entity_with_twin_properties(
            super::PersistedEntityTwinSwapCommand {
                association: &association,
                entity_kind: "settings",
                entity_key: "dev-1",
                expected_revision: Some(0),
                payload_for_revision: |revision| format!(r#"{{"revision":{revision}}}"#),
                additional_entities_for_revision: |revision| {
                    vec![PersistedEntityRecord {
                        entity_kind: "settings_history".to_string(),
                        entity_key: format!("dev-1-{revision}"),
                        payload_json: format!(r#"{{"revision":{revision}}}"#),
                    }]
                },
                twin_properties_for_revision: move |_| {
                    vec![AiotTwinPropertyUpsertCommand::new(
                        twin_association.clone(),
                        "dev-1",
                        "settingsRevision",
                    )
                    .with_desired_value_json("1".to_string())]
                },
            },
        );
        assert!(result.is_err());
        assert!(store
            .get_entity(&association, "settings", "dev-1")
            .expect("settings query")
            .is_none());
        assert!(store
            .get_entity(&association, "settings_history", "dev-1-1")
            .expect("history query")
            .is_none());
    }

    #[test]
    fn compare_and_swap_rolls_back_settings_when_history_insert_fails() {
        let store = PersistedEntityRepository::new_in_memory().expect("entity store");
        let association = AiotStorageAssociation::tenant_org(12, 0);
        store
            .upsert_entity(
                &association,
                "settings",
                "dev-1",
                r#"{"revision":1,"value":"old"}"#,
            )
            .expect("seed settings");
        store
            .upsert_entity(
                &association,
                "settings_history",
                "dev-1:2",
                r#"{"revision":"2"}"#,
            )
            .expect("seed history");

        let result = store.compare_and_swap_entity(
            &association,
            "settings",
            "dev-1",
            Some(1),
            |revision| format!(r#"{{"revision":{revision},"value":"new"}}"#),
            |revision| {
                vec![PersistedEntityRecord {
                    entity_kind: "settings_history".to_string(),
                    entity_key: format!("dev-1:{revision}"),
                    payload_json: format!(r#"{{"revision":"{revision}"}}"#),
                }]
            },
        );
        assert_eq!(result, Err(PersistedEntityError::Duplicate));
        let stored = store
            .get_entity(&association, "settings", "dev-1")
            .expect("settings query")
            .expect("settings remain");
        assert_eq!(stored.payload_json, r#"{"revision":1,"value":"old"}"#);
    }
}
