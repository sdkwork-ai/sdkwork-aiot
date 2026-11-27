//! Monotonic row-id allocation for SQL tables (`API_SPEC` store-level identity).

use crate::blocking_device_pool::DeviceDbTransaction;
use crate::dialect_sql::adapt_sqlite_placeholders;
use crate::{SqlBindValue, SqlDialect, SqlStatementPlan};

/// Tables whose physical row ids are allocated by this module.
///
/// This literal allowlist also bounds identifier interpolation during recovery.
pub(crate) const ALLOCATOR_OWNED_TABLES: &[&str] = &[
    "iot_device",
    "iot_command",
    "iot_command_delivery",
    "iot_device_session",
    "iot_device_event",
    "iot_device_twin",
    "iot_device_twin_property",
    "iot_device_credential",
    "iot_admin_entity",
    "iot_outbox_event",
    "iot_protocol_ingest_record",
    "iot_protocol_message_dead_letter",
];

/// Raises allocator high-water marks to at least `MAX(id) + 1` for every owned table.
///
/// Existing marks are never lowered. Callers must run this in the same transaction
/// as schema bootstrap or before allowing writers to use a recovered database.
pub(crate) async fn recover_row_id_allocators(
    tx: &mut DeviceDbTransaction<'_>,
) -> Result<(), sqlx::Error> {
    for table_name in ALLOCATOR_OWNED_TABLES {
        recover_row_id_allocator(tx, table_name).await?;
    }
    Ok(())
}

async fn recover_row_id_allocator(
    tx: &mut DeviceDbTransaction<'_>,
    table_name: &str,
) -> Result<(), sqlx::Error> {
    if !ALLOCATOR_OWNED_TABLES.contains(&table_name) {
        return Err(sqlx::Error::Configuration(
            "row-id allocator recovery table is not allowlisted".into(),
        ));
    }
    let max_sql = format!("SELECT COALESCE(MAX(id), 0) FROM {table_name}");
    let (max_id, dialect) = match tx {
        DeviceDbTransaction::Sqlite(connection) => (
            sqlx::query_scalar(sqlx::AssertSqlSafe(max_sql.as_str()))
                .fetch_one(&mut **connection)
                .await?,
            SqlDialect::Sqlite,
        ),
        DeviceDbTransaction::Postgres(connection) => (
            sqlx::query_scalar(sqlx::AssertSqlSafe(max_sql.as_str()))
                .fetch_one(&mut **connection)
                .await?,
            SqlDialect::Postgres,
        ),
    };
    let max_id: i64 = max_id;
    let next_id = max_id.checked_add(1).ok_or_else(|| {
        sqlx::Error::Configuration(format!("row-id space exhausted for {table_name}").into())
    })?;
    let sql = adapt_sqlite_placeholders(
        dialect,
        "INSERT INTO iot_row_id_allocator (table_name, next_id)
         VALUES (?1, ?2)
         ON CONFLICT(table_name) DO UPDATE SET next_id = excluded.next_id
         WHERE iot_row_id_allocator.next_id < excluded.next_id",
    );
    match tx {
        DeviceDbTransaction::Sqlite(connection) => {
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(table_name)
                .bind(next_id)
                .execute(&mut **connection)
                .await?;
        }
        DeviceDbTransaction::Postgres(connection) => {
            sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(table_name)
                .bind(next_id)
                .execute(&mut **connection)
                .await?;
        }
    }
    Ok(())
}

/// Maps ingest/dead-letter statement kinds to allocator table keys.
pub fn row_id_allocator_table_for_statement(statement_kind: &str) -> Option<&'static str> {
    match statement_kind {
        "idempotency_guard" => Some("iot_protocol_ingest_record"),
        "outbox_write" => Some("iot_outbox_event"),
        "dead_letter_write" => Some("iot_protocol_message_dead_letter"),
        _ => None,
    }
}

/// Prepends a monotonic row `id` bind for INSERT statements that declare `id` as the first placeholder.
pub async fn prepend_allocated_row_id_bind(
    tx: &mut DeviceDbTransaction<'_>,
    dialect: SqlDialect,
    mut statement: SqlStatementPlan,
) -> Result<SqlStatementPlan, sqlx::Error> {
    let Some(table) = row_id_allocator_table_for_statement(statement.statement_kind) else {
        return Ok(statement);
    };
    let row_id = allocate_row_id(tx, dialect, table).await?;
    statement.binds.insert(0, SqlBindValue::Int64(row_id));
    Ok(statement)
}

/// Allocates the next monotonic `id` for `table_name` inside an open device transaction.
pub async fn allocate_row_id(
    tx: &mut DeviceDbTransaction<'_>,
    dialect: SqlDialect,
    table_name: &str,
) -> Result<i64, sqlx::Error> {
    allocate_row_id_range(tx, dialect, table_name, 1).await
}

/// Allocates a contiguous ordinal range and returns its last ordinal.
///
/// The allocator update and the caller's writes share the open transaction, so
/// a rollback also releases the reserved ordinals. Reserving a range keeps large
/// batches to one allocator statement without changing single-row semantics.
pub(crate) async fn allocate_row_id_range(
    tx: &mut DeviceDbTransaction<'_>,
    dialect: SqlDialect,
    table_name: &str,
    count: usize,
) -> Result<i64, sqlx::Error> {
    if count == 0 {
        return Err(sqlx::Error::Configuration(
            "row-id allocation count must be positive".into(),
        ));
    }
    let count = i64::try_from(count).map_err(|_| {
        sqlx::Error::Configuration(
            format!("row-id allocation count overflow for {table_name}").into(),
        )
    })?;
    let sql = adapt_sqlite_placeholders(
        dialect,
        "INSERT INTO iot_row_id_allocator (table_name, next_id)
         VALUES (?1, ?2)
         ON CONFLICT(table_name) DO UPDATE SET next_id = iot_row_id_allocator.next_id + ?2
         RETURNING next_id",
    );
    let table_name = table_name.to_string();
    match tx {
        DeviceDbTransaction::Sqlite(connection) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(&table_name)
                .bind(count)
                .fetch_one(&mut **connection)
                .await
        }
        DeviceDbTransaction::Postgres(connection) => {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(&table_name)
                .bind(count)
                .fetch_one(&mut **connection)
                .await
        }
    }
}
