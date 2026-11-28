//! Rollout-aware firmware OTA resolution for device edge runtime polls.

use std::sync::Arc;

use sdkwork_aiot_storage::AiotStorageAssociation;
use serde_json::Value;
use sqlx::{ColumnIndex, Decode, Row, Type};

use crate::blocking_device_pool::DeviceDatabaseEngine;
use crate::device_database::open_aiot_device_database_from_env;
use crate::dialect_sql::adapt_sqlite_placeholders;
use crate::persisted_entity::{PersistedEntityError, PersistedEntityRepository};

pub const ENTITY_FIRMWARE_DEPLOYMENT: &str = "firmware_deployment";
pub const ENTITY_FIRMWARE_ARTIFACT: &str = "firmware_artifact";
pub const MAX_OTA_DEPLOYMENT_SCAN: i64 = 200;
pub const DEFAULT_ROLLOUT_DEVICE_BATCH: i64 = 200;

const DEPLOYMENT_STATE_PENDING: &str = "pending";
const DEPLOYMENT_STATE_OFFERED: &str = "offered";
const DEPLOYMENT_STATE_COMPLETED: &str = "completed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareOtaHint {
    pub version: String,
    pub url: String,
    pub force: u32,
}

#[derive(Debug, Clone)]
struct ScopedEntityRow {
    payload_json: String,
}

#[derive(Clone)]
pub struct FirmwareOtaCatalog {
    store: Arc<PersistedEntityRepository>,
}

impl FirmwareOtaCatalog {
    pub fn from_repository(store: PersistedEntityRepository) -> Self {
        Self {
            store: Arc::new(store),
        }
    }

    pub fn open_from_env() -> Option<Self> {
        open_aiot_device_database_from_env()
            .ok()
            .and_then(|database| database.persisted_entity_repository().ok())
            .map(Self::from_repository)
    }

    /// Resolves a firmware hint only when the device has one unambiguous stored scope.
    /// Callers with authenticated scope must use [`Self::resolve_for_device_in_scope`].
    pub fn resolve_for_device(
        &self,
        device_id: &str,
    ) -> Result<Option<FirmwareOtaHint>, PersistedEntityError> {
        let Some(association) = self.resolve_unique_device_scope(device_id)? else {
            return Ok(None);
        };
        self.resolve_for_device_in_scope(&association, device_id)
    }

    /// Resolves a pending deployment within the authenticated tenant and organization.
    pub fn resolve_for_device_in_scope(
        &self,
        association: &AiotStorageAssociation,
        device_id: &str,
    ) -> Result<Option<FirmwareOtaHint>, PersistedEntityError> {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            return Ok(None);
        }

        let Some(deployment) = self
            .list_deployments_for_device(association, device_id, DEPLOYMENT_STATE_PENDING)?
            .into_iter()
            .max_by(|left, right| left.deployment_id.cmp(&right.deployment_id))
        else {
            return Ok(None);
        };

        let artifact = self.get_entity(
            association,
            ENTITY_FIRMWARE_ARTIFACT,
            &deployment.artifact_id,
        )?;
        let artifact =
            parse_artifact_row(&artifact).ok_or(PersistedEntityError::PersistenceFailure)?;

        let Some((version, url, force)) = resolve_firmware_download_url(
            &artifact.artifact_id,
            &artifact.version,
            &artifact.resource_json,
        ) else {
            return Ok(None);
        };

        self.mark_deployment_offered(association, &deployment.deployment_id)?;

        Ok(Some(FirmwareOtaHint {
            version,
            url,
            force: deployment.force.max(force),
        }))
    }

    /// Marks a deployment completed after the device reports a successful OTA apply.
    pub fn mark_deployment_completed(
        &self,
        tenant_id: i64,
        organization_id: i64,
        deployment_id: &str,
    ) -> Result<(), PersistedEntityError> {
        self.mark_deployment_completed_in_scope(
            &AiotStorageAssociation::tenant_org(tenant_id, organization_id),
            deployment_id,
        )
    }

    /// Marks the latest offered deployment for an unambiguously scoped device completed.
    /// Callers with authenticated scope must use
    /// [`Self::mark_offered_deployment_completed_for_device_in_scope`].
    pub fn mark_offered_deployment_completed_for_device(
        &self,
        device_id: &str,
    ) -> Result<(), PersistedEntityError> {
        let association = self
            .resolve_unique_device_scope(device_id)?
            .ok_or(PersistedEntityError::NotFound)?;
        self.mark_offered_deployment_completed_for_device_in_scope(&association, device_id)
    }

    /// Marks the latest offered deployment completed within the supplied tenant and organization.
    pub fn mark_offered_deployment_completed_for_device_in_scope(
        &self,
        association: &AiotStorageAssociation,
        device_id: &str,
    ) -> Result<(), PersistedEntityError> {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            return Err(PersistedEntityError::NotFound);
        }

        let deployment = self
            .list_deployments_for_device(association, device_id, DEPLOYMENT_STATE_OFFERED)?
            .into_iter()
            .max_by(|left, right| left.deployment_id.cmp(&right.deployment_id))
            .ok_or(PersistedEntityError::NotFound)?;

        self.mark_deployment_completed_in_scope(association, &deployment.deployment_id)
    }

    /// Marks a deployment completed within the supplied tenant and organization.
    fn mark_deployment_completed_in_scope(
        &self,
        association: &AiotStorageAssociation,
        deployment_id: &str,
    ) -> Result<(), PersistedEntityError> {
        self.set_deployment_state(association, deployment_id, DEPLOYMENT_STATE_COMPLETED)
    }

    fn set_deployment_state(
        &self,
        association: &AiotStorageAssociation,
        deployment_id: &str,
        deployment_state: &str,
    ) -> Result<(), PersistedEntityError> {
        let Some(entity) =
            self.store
                .get_entity(association, ENTITY_FIRMWARE_DEPLOYMENT, deployment_id)?
        else {
            return Err(PersistedEntityError::NotFound);
        };
        let mut value: Value = serde_json::from_str(&entity.payload_json)
            .map_err(|_| PersistedEntityError::PersistenceFailure)?;
        let object = value
            .as_object_mut()
            .ok_or(PersistedEntityError::PersistenceFailure)?;
        object.insert(
            "deploymentState".to_string(),
            Value::String(deployment_state.to_string()),
        );
        let payload_json =
            serde_json::to_string(&value).map_err(|_| PersistedEntityError::PersistenceFailure)?;
        self.store.upsert_entity(
            association,
            ENTITY_FIRMWARE_DEPLOYMENT,
            deployment_id,
            &payload_json,
        )
    }

    fn get_entity(
        &self,
        association: &AiotStorageAssociation,
        entity_kind: &str,
        entity_key: &str,
    ) -> Result<ScopedEntityRow, PersistedEntityError> {
        self.store
            .get_entity(association, entity_kind, entity_key)?
            .map(|entity| ScopedEntityRow {
                payload_json: entity.payload_json,
            })
            .ok_or(PersistedEntityError::NotFound)
    }

    fn mark_deployment_offered(
        &self,
        association: &AiotStorageAssociation,
        deployment_id: &str,
    ) -> Result<(), PersistedEntityError> {
        self.set_deployment_state(association, deployment_id, DEPLOYMENT_STATE_OFFERED)
    }

    fn resolve_unique_device_scope(
        &self,
        device_id: &str,
    ) -> Result<Option<AiotStorageAssociation>, PersistedEntityError> {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            return Ok(None);
        }

        self.store
            .blocking_pool()
            .run_owned(|pool| async move {
                let sql = adapt_sqlite_placeholders(
                    pool.dialect(),
                    "SELECT tenant_id, organization_id
                     FROM iot_device
                     WHERE device_id = ?1
                     LIMIT 2",
                );
                let scopes = match pool.engine() {
                    DeviceDatabaseEngine::Sqlite => {
                        let sqlite_pool = pool.sqlite_pool().ok_or(sqlx::Error::RowNotFound)?;
                        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                            .bind(device_id)
                            .fetch_all(sqlite_pool)
                            .await?;
                        rows.into_iter()
                            .map(|row| {
                                Ok(AiotStorageAssociation::tenant_org(
                                    row.try_get("tenant_id")?,
                                    row.try_get("organization_id")?,
                                ))
                            })
                            .collect::<Result<Vec<AiotStorageAssociation>, sqlx::Error>>()?
                    }
                    DeviceDatabaseEngine::Postgres => {
                        let postgres_pool = pool.postgres_pool().ok_or(sqlx::Error::RowNotFound)?;
                        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                            .bind(device_id)
                            .fetch_all(postgres_pool)
                            .await?;
                        rows.into_iter()
                            .map(|row| {
                                Ok(AiotStorageAssociation::tenant_org(
                                    row.try_get("tenant_id")?,
                                    row.try_get("organization_id")?,
                                ))
                            })
                            .collect::<Result<Vec<AiotStorageAssociation>, sqlx::Error>>()?
                    }
                };
                Ok::<Option<AiotStorageAssociation>, sqlx::Error>(if scopes.len() == 1 {
                    scopes.into_iter().next()
                } else {
                    None
                })
            })
            .map_err(|_| PersistedEntityError::PersistenceFailure)
    }

    fn list_deployments_for_device(
        &self,
        association: &AiotStorageAssociation,
        device_id: &str,
        deployment_state: &str,
    ) -> Result<Vec<ParsedDeployment>, PersistedEntityError> {
        let tenant_id = association.tenant_id;
        let organization_id = association.organization_id;
        self.store
            .blocking_pool()
            .run_owned(|pool| async move {
                let dialect = pool.dialect();
                let device_id = device_id.to_string();
                let deployment_state = deployment_state.to_string();
                let entity_kind = ENTITY_FIRMWARE_DEPLOYMENT.to_string();
                let limit = MAX_OTA_DEPLOYMENT_SCAN;

                match pool.engine() {
                    DeviceDatabaseEngine::Sqlite => {
                        let list_sql = adapt_sqlite_placeholders(
                            dialect,
                            "SELECT payload_json
                             FROM iot_admin_entity
                             WHERE tenant_id = ?1
                               AND organization_id = ?2
                               AND entity_kind = ?3
                               AND status = 1
                               AND json_extract(payload_json, '$.deviceId') = ?4
                               AND json_extract(payload_json, '$.deploymentState') = ?5
                             ORDER BY entity_key DESC
                             LIMIT ?6",
                        );
                        let rows = sqlx::query(sqlx::AssertSqlSafe(list_sql.as_str()))
                            .bind(tenant_id)
                            .bind(organization_id)
                            .bind(&entity_kind)
                            .bind(device_id)
                            .bind(&deployment_state)
                            .bind(limit)
                            .fetch_all(
                                pool.sqlite_pool()
                                    .ok_or(PersistedEntityError::PersistenceFailure)?,
                            )
                            .await
                            .map_err(|_| PersistedEntityError::PersistenceFailure)?;
                        Ok::<Vec<ParsedDeployment>, PersistedEntityError>(parse_deployment_rows(
                            rows,
                        )?)
                    }
                    DeviceDatabaseEngine::Postgres => {
                        let list_sql = adapt_sqlite_placeholders(
                            dialect,
                            "SELECT payload_json
                             FROM iot_admin_entity
                             WHERE tenant_id = ?1
                               AND organization_id = ?2
                               AND entity_kind = ?3
                               AND status = 1
                               AND payload_json::jsonb ->> 'deviceId' = ?4
                               AND payload_json::jsonb ->> 'deploymentState' = ?5
                             ORDER BY entity_key DESC
                             LIMIT ?6",
                        );
                        let rows = sqlx::query(sqlx::AssertSqlSafe(list_sql.as_str()))
                            .bind(tenant_id)
                            .bind(organization_id)
                            .bind(&entity_kind)
                            .bind(device_id)
                            .bind(&deployment_state)
                            .bind(limit)
                            .fetch_all(
                                pool.postgres_pool()
                                    .ok_or(PersistedEntityError::PersistenceFailure)?,
                            )
                            .await
                            .map_err(|_| PersistedEntityError::PersistenceFailure)?;
                        Ok::<Vec<ParsedDeployment>, PersistedEntityError>(parse_deployment_rows(
                            rows,
                        )?)
                    }
                }
            })
            .map_err(|error| {
                eprintln!("sdkwork-aiot firmware_deployment_query_failed error={error:?}");
                PersistedEntityError::PersistenceFailure
            })
    }
}

fn parse_deployment_rows<R>(rows: Vec<R>) -> Result<Vec<ParsedDeployment>, PersistedEntityError>
where
    R: Row,
    usize: ColumnIndex<R>,
    for<'r> String: Decode<'r, R::Database> + Type<R::Database>,
{
    rows.into_iter()
        .map(|row| {
            let row = ScopedEntityRow {
                payload_json: row
                    .try_get(0usize)
                    .map_err(|_| PersistedEntityError::PersistenceFailure)?,
            };
            parse_deployment_row(&row).ok_or(PersistedEntityError::PersistenceFailure)
        })
        .collect()
}

#[derive(Debug, Clone)]
struct ParsedDeployment {
    deployment_id: String,
    artifact_id: String,
    force: u32,
}

#[derive(Debug, Clone)]
struct ParsedArtifact {
    artifact_id: String,
    version: String,
    resource_json: String,
}

fn parse_deployment_row(row: &ScopedEntityRow) -> Option<ParsedDeployment> {
    let value: Value = serde_json::from_str(&row.payload_json).ok()?;
    Some(ParsedDeployment {
        deployment_id: value.get("deploymentId")?.as_str()?.to_string(),
        artifact_id: value.get("artifactId")?.as_str()?.to_string(),
        force: value
            .get("force")
            .and_then(Value::as_u64)
            .map(|value| value as u32)
            .unwrap_or(0),
    })
}

fn parse_artifact_row(row: &ScopedEntityRow) -> Option<ParsedArtifact> {
    let value: Value = serde_json::from_str(&row.payload_json).ok()?;
    Some(ParsedArtifact {
        artifact_id: value.get("artifactId")?.as_str()?.to_string(),
        version: value.get("version")?.as_str()?.to_string(),
        resource_json: value
            .get("resourceJson")
            .and_then(Value::as_str)
            .unwrap_or("{}")
            .to_string(),
    })
}

pub fn resolve_firmware_download_url(
    artifact_id: &str,
    version: &str,
    resource_json: &str,
) -> Option<(String, String, u32)> {
    if let Ok(value) = serde_json::from_str::<Value>(resource_json) {
        let force = value
            .get("force")
            .and_then(Value::as_u64)
            .map(|value| value as u32)
            .unwrap_or(0);

        for key in ["downloadUrl", "url", "publicUrl"] {
            if let Some(url) = value
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
            {
                return Some((version.to_string(), url.to_string(), force));
            }
        }

        if let Some(node_id) = drive_node_id_from_media_resource(&value) {
            if let Some(base) = firmware_download_base_url() {
                return Some((
                    version.to_string(),
                    format!("{base}/drive/nodes/{node_id}"),
                    force,
                ));
            }
        }

        if let Some(blob_id) = value
            .get("objectBlobId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if let Some(base) = firmware_download_base_url() {
                return Some((
                    version.to_string(),
                    format!("{base}/blobs/{blob_id}"),
                    force,
                ));
            }
        }
    }

    firmware_download_base_url().map(|base| {
        (
            version.to_string(),
            format!("{base}/artifacts/{artifact_id}"),
            0,
        )
    })
}

fn drive_node_id_from_media_resource(value: &Value) -> Option<String> {
    let source = value.get("source").and_then(Value::as_str);
    if source == Some("drive") {
        if let Some(id) = value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_string());
        }
    }

    let uri = value
        .get("uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|uri| !uri.is_empty())?;
    let prefix = "drive://nodes/";
    if !uri.starts_with(prefix) {
        return None;
    }
    let node_id = uri[prefix.len()..].trim_matches('/');
    if node_id.is_empty() {
        return None;
    }
    Some(node_id.to_string())
}

fn firmware_download_base_url() -> Option<String> {
    std::env::var("SDKWORK_AIOT_FIRMWARE_DOWNLOAD_BASE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_firmware_download_url_prefers_explicit_download_url() {
        let (version, url, force) = resolve_firmware_download_url(
            "artifact-1",
            "2.0.0",
            r#"{"downloadUrl":"https://cdn.example.com/fw.bin","force":1}"#,
        )
        .expect("url");
        assert_eq!(version, "2.0.0");
        assert_eq!(url, "https://cdn.example.com/fw.bin");
        assert_eq!(force, 1);
    }

    #[test]
    fn resolve_firmware_download_url_maps_drive_media_resource_to_gateway_path() {
        std::env::set_var(
            "SDKWORK_AIOT_FIRMWARE_DOWNLOAD_BASE_URL",
            "https://edge.aiot.example.com/iot/firmware",
        );
        let (version, url, force) = resolve_firmware_download_url(
            "artifact-drive",
            "3.0.0",
            r#"{"id":"drive-node-001","kind":"archive","source":"drive","uri":"drive://nodes/drive-node-001"}"#,
        )
        .expect("drive url");
        std::env::remove_var("SDKWORK_AIOT_FIRMWARE_DOWNLOAD_BASE_URL");
        assert_eq!(version, "3.0.0");
        assert_eq!(
            url,
            "https://edge.aiot.example.com/iot/firmware/drive/nodes/drive-node-001"
        );
        assert_eq!(force, 0);
    }

    #[test]
    fn catalog_resolves_pending_deployment_for_device() {
        let store = PersistedEntityRepository::new_in_memory().expect("repo");
        let catalog = FirmwareOtaCatalog::from_repository(
            PersistedEntityRepository::from_blocking_pool(store.blocking_pool())
                .expect("repo clone"),
        );
        let association = AiotStorageAssociation::tenant_org(100001, 0);

        let artifact_payload = r#"{"artifactId":"firmware-artifact-0001","version":"2.0.0","resourceJson":"{\"downloadUrl\":\"https://cdn.example.com/fw-2.bin\"}"}"#;
        store
            .upsert_entity(
                &association,
                ENTITY_FIRMWARE_ARTIFACT,
                "firmware-artifact-0001",
                artifact_payload,
            )
            .expect("artifact");

        let deployment_payload = r#"{"deploymentId":"firmware-deployment-0001","tenantId":100001,"organizationId":0,"rolloutId":"firmware-rollout-0001","artifactId":"firmware-artifact-0001","deviceId":"device-ota-001","deploymentState":"pending","force":1}"#;
        store
            .upsert_entity(
                &association,
                ENTITY_FIRMWARE_DEPLOYMENT,
                "firmware-deployment-0001",
                deployment_payload,
            )
            .expect("deployment");

        let hint = catalog
            .resolve_for_device_in_scope(&association, "device-ota-001")
            .expect("ota query")
            .expect("ota hint");
        assert_eq!(hint.version, "2.0.0");
        assert_eq!(hint.url, "https://cdn.example.com/fw-2.bin");
        assert_eq!(hint.force, 1);

        let offered = store
            .get_entity(
                &association,
                ENTITY_FIRMWARE_DEPLOYMENT,
                "firmware-deployment-0001",
            )
            .expect("deployment query")
            .expect("deployment entity");
        assert!(offered
            .payload_json
            .contains(r#""deploymentState":"offered""#));

        assert!(
            catalog
                .resolve_for_device_in_scope(&association, "device-ota-001")
                .expect("ota query")
                .is_none(),
            "offered deployments must not be re-served on subsequent OTA polls",
        );

        catalog
            .mark_offered_deployment_completed_for_device_in_scope(&association, "device-ota-001")
            .expect("complete offered deployment");
        assert!(
            catalog
                .mark_offered_deployment_completed_for_device_in_scope(
                    &association,
                    "device-ota-001",
                )
                .is_err(),
            "completed deployments must not be completed twice",
        );
        assert!(
            catalog
                .resolve_for_device("device-ota-001")
                .expect("legacy ota query")
                .is_none(),
            "legacy device-only lookup must not fall back to deployment rows",
        );
    }

    #[test]
    fn catalog_fails_closed_when_the_latest_deployment_is_malformed() {
        let store = PersistedEntityRepository::new_in_memory().expect("repo");
        let catalog = FirmwareOtaCatalog::from_repository(
            PersistedEntityRepository::from_blocking_pool(store.blocking_pool())
                .expect("repo clone"),
        );
        let association = AiotStorageAssociation::tenant_org(100001, 0);
        store
            .upsert_entity(
                &association,
                ENTITY_FIRMWARE_DEPLOYMENT,
                "firmware-deployment-0001",
                r#"{"deploymentId":"firmware-deployment-0001","artifactId":"artifact-1","deviceId":"device-ota-001","deploymentState":"pending"}"#,
            )
            .expect("older deployment");
        store
            .upsert_entity(
                &association,
                ENTITY_FIRMWARE_DEPLOYMENT,
                "firmware-deployment-0002",
                "{not-json",
            )
            .expect("malformed deployment");

        assert!(catalog
            .resolve_for_device_in_scope(&association, "device-ota-001")
            .is_err());
        let older = store
            .get_entity(
                &association,
                ENTITY_FIRMWARE_DEPLOYMENT,
                "firmware-deployment-0001",
            )
            .expect("older deployment query")
            .expect("older deployment");
        assert!(older
            .payload_json
            .contains(r#""deploymentState":"pending""#));
    }

    #[test]
    fn catalog_scoped_resolution_and_completion_isolate_tenant_and_organization() {
        let store = PersistedEntityRepository::new_in_memory().expect("repo");
        let catalog = FirmwareOtaCatalog::from_repository(
            PersistedEntityRepository::from_blocking_pool(store.blocking_pool())
                .expect("repo clone"),
        );
        let scopes = [
            AiotStorageAssociation::tenant_org(100001, 10),
            AiotStorageAssociation::tenant_org(100001, 11),
            AiotStorageAssociation::tenant_org(100002, 10),
        ];

        for (index, association) in scopes.iter().enumerate() {
            let version = format!("2.{index}.0");
            let artifact_payload = format!(
                r#"{{"artifactId":"shared-artifact","version":"{version}","resourceJson":"{{\"downloadUrl\":\"https://cdn.example.com/fw-{version}.bin\"}}"}}"#
            );
            store
                .upsert_entity(
                    association,
                    ENTITY_FIRMWARE_ARTIFACT,
                    "shared-artifact",
                    &artifact_payload,
                )
                .expect("artifact");
            let deployment_payload = format!(
                r#"{{"deploymentId":"shared-deployment","tenantId":{},"organizationId":{},"artifactId":"shared-artifact","deviceId":"shared-device","deploymentState":"pending","force":1}}"#,
                association.tenant_id, association.organization_id
            );
            store
                .upsert_entity(
                    association,
                    ENTITY_FIRMWARE_DEPLOYMENT,
                    "shared-deployment",
                    &deployment_payload,
                )
                .expect("deployment");
        }

        for (index, association) in scopes.iter().enumerate() {
            let hint = catalog
                .resolve_for_device_in_scope(association, "shared-device")
                .expect("scoped ota query")
                .expect("scoped ota hint");
            assert_eq!(hint.version, format!("2.{index}.0"));
        }

        let foreign = AiotStorageAssociation::tenant_org(100003, 12);
        assert!(
            catalog
                .resolve_for_device_in_scope(&foreign, "shared-device")
                .expect("foreign ota query")
                .is_none(),
            "another scope must not receive a same-device deployment"
        );
        assert!(
            catalog
                .resolve_for_device("shared-device")
                .expect("legacy ota query")
                .is_none(),
            "ambiguous device-only lookup must fail closed"
        );
        assert!(
            catalog
                .mark_offered_deployment_completed_for_device("shared-device")
                .is_err(),
            "ambiguous device-only completion must fail closed"
        );

        catalog
            .mark_offered_deployment_completed_for_device_in_scope(&scopes[0], "shared-device")
            .expect("complete scoped deployment");
        for (index, association) in scopes.iter().enumerate() {
            let entity = store
                .get_entity(association, ENTITY_FIRMWARE_DEPLOYMENT, "shared-deployment")
                .expect("deployment query")
                .expect("deployment entity");
            let expected = if index == 0 { "completed" } else { "offered" };
            assert!(
                entity
                    .payload_json
                    .contains(&format!(r#""deploymentState":"{expected}""#)),
                "scope {association:?} retained its own deployment state"
            );
        }
    }
}
