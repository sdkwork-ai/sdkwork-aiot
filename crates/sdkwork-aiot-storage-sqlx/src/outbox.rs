use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sdkwork_aiot_storage::{
    AiotOutboxPendingEvent, OutboxEventRepository, OutboxEventRepositoryError,
    OUTBOX_STATUS_CLAIMED, OUTBOX_STATUS_FAILED, OUTBOX_STATUS_PENDING, OUTBOX_STATUS_PUBLISHED,
};
use sdkwork_utils_rust::uuid;
use sqlx::Row;

use crate::blocking_device_pool::{BlockingDevicePool, DeviceDatabaseEngine, DeviceDbTransaction};
use crate::dialect_sql::{adapt_placeholders_with_casts, SqlCast};
use crate::schema::ensure_device_schema;
use crate::sqlite_sync::{sqlite_connect_url, BlockingSqlitePool};
use crate::SqlDialect;

const OUTBOX_RETRY_BASE_SECONDS: i64 = 5;
const OUTBOX_CLAIM_LEASE_SECONDS: i64 = 60;

pub struct SqlxOutboxEventRepository {
    db: BlockingDevicePool,
}

impl SqlxOutboxEventRepository {
    pub fn from_blocking_pool(db: BlockingDevicePool) -> Result<Self, sqlx::Error> {
        ensure_device_schema(&db)?;
        Ok(Self { db })
    }

    pub fn open(path_or_uri: impl AsRef<Path>) -> Result<Self, sqlx::Error> {
        let url = sqlite_connect_url(path_or_uri.as_ref().to_string_lossy().as_ref());
        let sqlite = BlockingSqlitePool::connect(&url)?;
        Self::from_blocking_pool(BlockingDevicePool::Sqlite(sqlite))
    }
}

impl OutboxEventRepository for SqlxOutboxEventRepository {
    fn pending_lag_count(&self) -> u64 {
        self.db
            .run_owned(|pool| async move {
                let dialect = pool.dialect();
                let sql = adapt_placeholders_with_casts(
                    dialect,
                    &format!(
                        "SELECT COUNT(1) FROM iot_outbox_event
                         WHERE status = ?1
                            OR (status = ?2 AND next_attempt_at IS NOT NULL AND next_attempt_at <= {})",
                        database_now_sql(dialect)
                    ),
                    &[],
                );
                let count: i64 = match pool.engine() {
                    DeviceDatabaseEngine::Sqlite => {
                        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
                            .bind(OUTBOX_STATUS_PENDING)
                            .bind(OUTBOX_STATUS_CLAIMED)
                            .fetch_one(pool.sqlite_pool().expect("sqlite pool"))
                            .await?
                    }
                    DeviceDatabaseEngine::Postgres => {
                        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
                            .bind(OUTBOX_STATUS_PENDING)
                            .bind(OUTBOX_STATUS_CLAIMED)
                            .fetch_one(pool.postgres_pool().expect("postgres pool"))
                            .await?
                    }
                };
                Ok::<u64, sqlx::Error>(count.max(0) as u64)
            })
            .unwrap_or(0)
    }

    fn claim_pending_batch(
        &self,
        limit: usize,
    ) -> Result<Vec<AiotOutboxPendingEvent>, OutboxEventRepositoryError> {
        let limit = limit.max(1) as i64;
        let lease_until = format_rfc3339(
            SystemTime::now() + Duration::from_secs(OUTBOX_CLAIM_LEASE_SECONDS as u64),
        );
        // A fresh random batch nonce plus the row primary key yields a distinct,
        // unpredictable opaque owner token for every claimed event.
        let owner_token = uuid();
        self.db
            .with_device_transaction(|mut tx, dialect| {
                let lease_until = lease_until.clone();
                let owner_token = owner_token.clone();
                Box::pin(async move {
                    let claim_sql = outbox_claim_sql(dialect);
                    match &mut tx {
                        DeviceDbTransaction::Sqlite(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(claim_sql.as_str()))
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&lease_until)
                                .bind(&owner_token)
                                .bind(OUTBOX_STATUS_PENDING)
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(limit)
                                .execute(&mut **connection)
                                .await?;
                        }
                        DeviceDbTransaction::Postgres(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(claim_sql.as_str()))
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&lease_until)
                                .bind(&owner_token)
                                .bind(OUTBOX_STATUS_PENDING)
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(limit)
                                .execute(&mut **connection)
                                .await?;
                        }
                    }

                    let select_sql = adapt_placeholders_with_casts(
                        dialect,
                        "SELECT tenant_id, organization_id, event_id, event_type, event_version,
                                aggregate_type, aggregate_id, payload, trace_id, attempt_count,
                                claim_owner_token, next_attempt_at
                         FROM iot_outbox_event
                         WHERE status = ?1 AND claim_owner_token LIKE ?2 || ':%'
                           AND next_attempt_at = ?3
                         ORDER BY created_at ASC, id ASC
                         LIMIT ?4",
                        &[(3, SqlCast::Timestamp)],
                    );
                    match &mut tx {
                        DeviceDbTransaction::Sqlite(connection) => {
                            let rows = sqlx::query(sqlx::AssertSqlSafe(select_sql.as_str()))
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&owner_token)
                                .bind(&lease_until)
                                .bind(limit)
                                .fetch_all(&mut **connection)
                                .await?;
                            Ok(rows
                                .iter()
                                .filter_map(row_to_pending_event)
                                .collect::<Vec<_>>())
                        }
                        DeviceDbTransaction::Postgres(connection) => {
                            let rows = sqlx::query(sqlx::AssertSqlSafe(select_sql.as_str()))
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&owner_token)
                                .bind(&lease_until)
                                .bind(limit)
                                .fetch_all(&mut **connection)
                                .await?;
                            Ok(rows
                                .iter()
                                .filter_map(row_to_pending_event_postgres)
                                .collect::<Vec<_>>())
                        }
                    }
                })
            })
            .map_err(|_: sqlx::Error| OutboxEventRepositoryError::PersistenceFailure)
    }

    fn mark_published(
        &self,
        tenant_id: i64,
        event_id: &str,
        claim_owner_token: &str,
    ) -> Result<(), OutboxEventRepositoryError> {
        let now = current_rfc3339_timestamp();
        let event_id = event_id.to_string();
        let claim_owner_token = claim_owner_token.to_string();
        let changed = self
            .db
            .run_owned(|pool| async move {
                let dialect = pool.dialect();
                let sql = adapt_placeholders_with_casts(
                    dialect,
                    &format!(
                        "UPDATE iot_outbox_event
                         SET status = ?1, published_at = ?2, next_attempt_at = NULL,
                             claim_owner_token = NULL
                         WHERE tenant_id = ?3 AND event_id = ?4 AND status = ?5
                           AND claim_owner_token = ?6 AND next_attempt_at > {}",
                        database_now_sql(dialect)
                    ),
                    &[(2, SqlCast::Timestamp)],
                );
                let changed: i64 = match pool.engine() {
                    DeviceDatabaseEngine::Sqlite => sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                        .bind(OUTBOX_STATUS_PUBLISHED)
                        .bind(&now)
                        .bind(tenant_id)
                        .bind(&event_id)
                        .bind(OUTBOX_STATUS_CLAIMED)
                        .bind(&claim_owner_token)
                        .execute(pool.sqlite_pool().expect("sqlite pool"))
                        .await?
                        .rows_affected() as i64,
                    DeviceDatabaseEngine::Postgres => {
                        sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                            .bind(OUTBOX_STATUS_PUBLISHED)
                            .bind(&now)
                            .bind(tenant_id)
                            .bind(&event_id)
                            .bind(OUTBOX_STATUS_CLAIMED)
                            .bind(&claim_owner_token)
                            .execute(pool.postgres_pool().expect("postgres pool"))
                            .await?
                            .rows_affected() as i64
                    }
                };
                Ok::<i64, sqlx::Error>(changed)
            })
            .map_err(|_: sqlx::Error| OutboxEventRepositoryError::PersistenceFailure)?;
        claim_result(changed)
    }

    fn record_publish_failure(
        &self,
        tenant_id: i64,
        event_id: &str,
        claim_owner_token: &str,
        max_attempts: u32,
    ) -> Result<(), OutboxEventRepositoryError> {
        let event_id = event_id.to_string();
        let claim_owner_token = claim_owner_token.to_string();
        let changed = self
            .db
            .with_device_transaction(|mut tx, dialect| {
                let event_id = event_id.clone();
                let claim_owner_token = claim_owner_token.clone();
                Box::pin(async move {
                    // Lock before reading the attempt count. Without FOR UPDATE, two
                    // PostgreSQL completions could compute the same retry transition.
                    let select_sql = match dialect {
                        SqlDialect::Postgres => adapt_placeholders_with_casts(
                            dialect,
                            &format!(
                                "SELECT attempt_count FROM iot_outbox_event
                                 WHERE tenant_id = ?1 AND event_id = ?2 AND status = ?3
                                   AND claim_owner_token = ?4 AND next_attempt_at > {}
                                 FOR UPDATE",
                                database_now_sql(dialect)
                            ),
                            &[],
                        ),
                        SqlDialect::Sqlite => adapt_placeholders_with_casts(
                            dialect,
                            &format!(
                                "SELECT attempt_count FROM iot_outbox_event
                                 WHERE tenant_id = ?1 AND event_id = ?2 AND status = ?3
                                   AND claim_owner_token = ?4 AND next_attempt_at > {}",
                                database_now_sql(dialect)
                            ),
                            &[],
                        ),
                    };
                    let attempt_count: i32 = match &mut tx {
                        DeviceDbTransaction::Sqlite(connection) => {
                            let row = sqlx::query(sqlx::AssertSqlSafe(select_sql.as_str()))
                                .bind(tenant_id)
                                .bind(&event_id)
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&claim_owner_token)
                                .fetch_optional(&mut **connection)
                                .await?;
                            let Some(row) = row else {
                                return Ok(0_i64);
                            };
                            row.try_get("attempt_count")?
                        }
                        DeviceDbTransaction::Postgres(connection) => {
                            let row = sqlx::query(sqlx::AssertSqlSafe(select_sql.as_str()))
                                .bind(tenant_id)
                                .bind(&event_id)
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&claim_owner_token)
                                .fetch_optional(&mut **connection)
                                .await?;
                            let Some(row) = row else {
                                return Ok(0_i64);
                            };
                            row.try_get("attempt_count")?
                        }
                    };
                    let next_attempt = attempt_count.saturating_add(1);
                    let backoff_seconds =
                        OUTBOX_RETRY_BASE_SECONDS.saturating_mul(1_i64 << next_attempt.min(6));
                    let next_attempt_at = format_rfc3339(
                        SystemTime::now() + Duration::from_secs(backoff_seconds as u64),
                    );
                    let status = if next_attempt as u32 >= max_attempts {
                        OUTBOX_STATUS_FAILED
                    } else {
                        OUTBOX_STATUS_PENDING
                    };
                    let update_sql = adapt_placeholders_with_casts(
                        dialect,
                        &format!(
                            "UPDATE iot_outbox_event
                             SET attempt_count = ?1, next_attempt_at = ?2, status = ?3,
                                 claim_owner_token = NULL
                             WHERE tenant_id = ?4 AND event_id = ?5 AND status = ?6
                               AND claim_owner_token = ?7 AND next_attempt_at > {}",
                            database_now_sql(dialect)
                        ),
                        &[(2, SqlCast::Timestamp)],
                    );
                    let changed: i64 = match &mut tx {
                        DeviceDbTransaction::Sqlite(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                                .bind(next_attempt)
                                .bind(next_attempt_at)
                                .bind(status)
                                .bind(tenant_id)
                                .bind(&event_id)
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&claim_owner_token)
                                .execute(&mut **connection)
                                .await?
                                .rows_affected() as i64
                        }
                        DeviceDbTransaction::Postgres(connection) => {
                            sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
                                .bind(next_attempt)
                                .bind(next_attempt_at)
                                .bind(status)
                                .bind(tenant_id)
                                .bind(&event_id)
                                .bind(OUTBOX_STATUS_CLAIMED)
                                .bind(&claim_owner_token)
                                .execute(&mut **connection)
                                .await?
                                .rows_affected() as i64
                        }
                    };
                    Ok(changed)
                })
            })
            .map_err(|_: sqlx::Error| OutboxEventRepositoryError::PersistenceFailure)?;
        claim_result(changed)
    }
}

fn claim_result(changed: i64) -> Result<(), OutboxEventRepositoryError> {
    if changed == 0 {
        Err(OutboxEventRepositoryError::ClaimLost)
    } else {
        Ok(())
    }
}

fn database_now_sql(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Postgres => "CURRENT_TIMESTAMP",
        SqlDialect::Sqlite => "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
    }
}

fn outbox_claim_sql(dialect: SqlDialect) -> String {
    let now = database_now_sql(dialect);
    let sql = match dialect {
        SqlDialect::Sqlite => {
            format!(
                "UPDATE iot_outbox_event
                 SET status = ?1, next_attempt_at = ?2,
                     claim_owner_token = ?3 || ':' || CAST(id AS TEXT)
                 WHERE rowid IN (
                   SELECT rowid FROM iot_outbox_event
                   WHERE (status = ?4 AND (next_attempt_at IS NULL OR next_attempt_at <= {now}))
                      OR (status = ?5 AND next_attempt_at IS NOT NULL AND next_attempt_at <= {now})
                   ORDER BY created_at ASC, id ASC
                   LIMIT ?6
                 )"
            )
        }
        SqlDialect::Postgres => {
            format!(
                "UPDATE iot_outbox_event
                 SET status = ?1, next_attempt_at = ?2,
                     claim_owner_token = ?3 || ':' || CAST(id AS TEXT)
                 WHERE id IN (
                   SELECT id FROM iot_outbox_event
                   WHERE (status = ?4 AND (next_attempt_at IS NULL OR next_attempt_at <= {now}))
                      OR (status = ?5 AND next_attempt_at IS NOT NULL AND next_attempt_at <= {now})
                   ORDER BY created_at ASC, id ASC
                   LIMIT ?6
                   FOR UPDATE SKIP LOCKED
                 )"
            )
        }
    };
    adapt_placeholders_with_casts(dialect, &sql, &[(2, SqlCast::Timestamp)])
}

fn row_to_pending_event(row: &sqlx::sqlite::SqliteRow) -> Option<AiotOutboxPendingEvent> {
    Some(AiotOutboxPendingEvent {
        tenant_id: row.try_get("tenant_id").ok()?,
        organization_id: row.try_get("organization_id").ok()?,
        event_id: row.try_get("event_id").ok()?,
        event_type: row.try_get("event_type").ok()?,
        event_version: row.try_get("event_version").ok()?,
        aggregate_type: row.try_get("aggregate_type").ok()?,
        aggregate_id: row.try_get("aggregate_id").ok()?,
        payload_json: row.try_get("payload").ok()?,
        trace_id: row.try_get("trace_id").ok(),
        attempt_count: row.try_get("attempt_count").ok()?,
        claim_owner_token: row.try_get("claim_owner_token").ok()?,
        claim_lease_expires_at: row.try_get("next_attempt_at").ok()?,
    })
}

fn row_to_pending_event_postgres(row: &sqlx::postgres::PgRow) -> Option<AiotOutboxPendingEvent> {
    Some(AiotOutboxPendingEvent {
        tenant_id: row.try_get("tenant_id").ok()?,
        organization_id: row.try_get("organization_id").ok()?,
        event_id: row.try_get("event_id").ok()?,
        event_type: row.try_get("event_type").ok()?,
        event_version: row.try_get("event_version").ok()?,
        aggregate_type: row.try_get("aggregate_type").ok()?,
        aggregate_id: row.try_get("aggregate_id").ok()?,
        payload_json: row.try_get("payload").ok()?,
        trace_id: row.try_get("trace_id").ok(),
        attempt_count: row.try_get("attempt_count").ok()?,
        claim_owner_token: row.try_get("claim_owner_token").ok()?,
        claim_lease_expires_at: crate::row_decode::read_postgres_timestamp(row, "next_attempt_at")
            .ok()?,
    })
}

fn current_rfc3339_timestamp() -> String {
    format_rfc3339(SystemTime::now())
}

pub(crate) fn current_rfc3339_timestamp_for_insert() -> String {
    current_rfc3339_timestamp()
}

fn format_rfc3339(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = secs / 86_400;
    let remaining = secs % 86_400;
    let hours = remaining / 3_600;
    let minutes = (remaining % 3_600) / 60;
    let seconds = remaining % 60;
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{millis:03}Z")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use super::*;

    static NEXT_DB: AtomicU64 = AtomicU64::new(1);

    fn repository() -> SqlxOutboxEventRepository {
        let id = NEXT_DB.fetch_add(1, Ordering::Relaxed);
        let url = format!("file:aiot-outbox-test-{id}?mode=memory&cache=shared");
        let pool = BlockingSqlitePool::connect(&url).expect("connect sqlite");
        SqlxOutboxEventRepository::from_blocking_pool(BlockingDevicePool::Sqlite(pool))
            .expect("schema")
    }

    fn insert_event(repository: &SqlxOutboxEventRepository, event_id: &str) {
        insert_event_with_id(repository, 1, event_id);
    }

    fn insert_event_with_id(repository: &SqlxOutboxEventRepository, id: i64, event_id: &str) {
        repository
            .db
            .run(async {
                sqlx::query(
                    "INSERT INTO iot_outbox_event
                     (id, uuid, tenant_id, organization_id, data_scope, event_id, event_type,
                      event_version, aggregate_type, aggregate_id, payload, status, attempt_count,
                      created_at)
                     VALUES (?1, 'outbox-test', 100001, 0, 0, ?2, 'iot.test', '1',
                             'device', 'device-001', '{}', 0, 0, ?3)",
                )
                .bind(id)
                .bind(event_id)
                .bind(current_rfc3339_timestamp())
                .execute(repository.db.sqlite_pool().expect("sqlite pool"))
                .await?;
                Ok::<_, sqlx::Error>(())
            })
            .expect("insert outbox event");
    }

    fn expire_claim(repository: &SqlxOutboxEventRepository) {
        repository
            .db
            .run(async {
                sqlx::query(
                    "UPDATE iot_outbox_event SET next_attempt_at = '2000-01-01T00:00:00.000Z'",
                )
                .execute(repository.db.sqlite_pool().expect("sqlite pool"))
                .await?;
                Ok::<_, sqlx::Error>(())
            })
            .expect("expire claim");
    }

    #[test]
    fn each_event_in_a_claim_batch_receives_a_distinct_owner_token() {
        let repository = repository();
        insert_event_with_id(&repository, 1, "event-001");
        insert_event_with_id(&repository, 2, "event-002");
        let claimed = repository.claim_pending_batch(2).expect("claim");
        assert_eq!(claimed.len(), 2);
        assert_ne!(claimed[0].claim_owner_token, claimed[1].claim_owner_token);
    }

    #[test]
    fn completion_rejects_wrong_owner_and_duplicate_ack() {
        let repository = repository();
        insert_event(&repository, "event-001");
        let claimed = repository.claim_pending_batch(1).expect("claim");
        assert_eq!(claimed.len(), 1);
        assert!(!claimed[0].claim_owner_token.is_empty());
        assert!(claimed[0].claim_lease_expires_at > current_rfc3339_timestamp());

        assert_eq!(
            repository.mark_published(100001, "event-001", "wrong-owner"),
            Err(OutboxEventRepositoryError::ClaimLost)
        );
        assert_eq!(
            repository.record_publish_failure(100001, "event-001", "wrong-owner", 3),
            Err(OutboxEventRepositoryError::ClaimLost)
        );
        repository
            .mark_published(100001, "event-001", &claimed[0].claim_owner_token)
            .expect("publish");
        assert_eq!(
            repository.mark_published(100001, "event-001", &claimed[0].claim_owner_token),
            Err(OutboxEventRepositoryError::ClaimLost)
        );
    }

    #[test]
    fn expired_claim_is_reclaimed_and_old_owner_cannot_ack_or_retry() {
        let repository = repository();
        insert_event(&repository, "event-001");
        let old = repository
            .claim_pending_batch(1)
            .expect("first claim")
            .remove(0);
        assert_eq!(repository.pending_lag_count(), 0);
        expire_claim(&repository);
        assert_eq!(repository.pending_lag_count(), 1);

        assert_eq!(
            repository.mark_published(100001, "event-001", &old.claim_owner_token),
            Err(OutboxEventRepositoryError::ClaimLost)
        );
        assert_eq!(
            repository.record_publish_failure(100001, "event-001", &old.claim_owner_token, 3),
            Err(OutboxEventRepositoryError::ClaimLost)
        );

        let new = repository
            .claim_pending_batch(1)
            .expect("reclaim")
            .remove(0);
        assert_ne!(new.claim_owner_token, old.claim_owner_token);
        assert_eq!(
            repository.mark_published(100001, "event-001", &old.claim_owner_token),
            Err(OutboxEventRepositoryError::ClaimLost)
        );
        assert_eq!(
            repository.record_publish_failure(100001, "event-001", &old.claim_owner_token, 3),
            Err(OutboxEventRepositoryError::ClaimLost)
        );
        repository
            .record_publish_failure(100001, "event-001", &new.claim_owner_token, 3)
            .expect("new owner retry");

        let retry = repository
            .claim_pending_batch(1)
            .expect("claim remains leased");
        assert!(retry.is_empty());
        expire_claim(&repository);
        let retry = repository
            .claim_pending_batch(1)
            .expect("retry due")
            .remove(0);
        assert_eq!(retry.attempt_count, 1);
        assert_ne!(retry.claim_owner_token, new.claim_owner_token);
        repository
            .mark_published(100001, "event-001", &retry.claim_owner_token)
            .expect("publish retry");
    }

    #[test]
    fn future_retry_is_not_claimed_before_due_time() {
        let repository = repository();
        insert_event(&repository, "event-001");
        let claimed = repository.claim_pending_batch(1).expect("claim").remove(0);
        repository
            .record_publish_failure(100001, "event-001", &claimed.claim_owner_token, 3)
            .expect("retry");
        assert!(repository
            .claim_pending_batch(1)
            .expect("not due")
            .is_empty());
    }

    #[test]
    fn concurrent_claims_assign_an_event_to_exactly_one_owner() {
        let repository = Arc::new(repository());
        insert_event(&repository, "event-001");
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let repository = repository.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                repository.claim_pending_batch(1).expect("claim")
            }));
        }
        let batches = handles
            .into_iter()
            .map(|handle| handle.join().expect("claim thread"))
            .collect::<Vec<_>>();
        assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 1);
    }
}
