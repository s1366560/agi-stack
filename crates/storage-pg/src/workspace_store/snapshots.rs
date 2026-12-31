//! Separated persistence for VM snapshots (`workspace_vm_snapshots`, strictly
//! `covers_external_volume = FALSE`) and workspace/volume-native versions
//! (`workspace_volume_versions`) per RFC 0002 §3.2 & §5.1.

use agistack_core::ports::{CoreError, CoreResult};
use serde_json::Value;
use sqlx::Row;

use crate::sql_util::{normalize_project, normalize_tenant};
use crate::workspace_store::{validate_ident, PgWorkspaceStore};

/// Row from `workspace_vm_snapshots` (memory/rootfs only; never external Volumes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgVmSnapshotRow {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub vm_snapshot_id: String,
    pub mode: String,
    pub backend: Option<String>,
    pub remote_status: Option<String>,
    pub attached_volume_ids_json: Value,
    pub covers_external_volume: bool,
    pub expires_at_ms: Option<i64>,
    pub created_by_user_id: Option<String>,
    pub created_at_ms: i64,
}

/// Input for recording a VM snapshot reference.
#[derive(Debug, Clone)]
pub struct PgRecordVmSnapshot {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub vm_snapshot_id: String,
    pub mode: String,
    pub backend: Option<String>,
    pub remote_status: Option<String>,
    pub attached_volume_ids_json: Value,
    pub expires_at_ms: Option<i64>,
    pub created_by_user_id: Option<String>,
}

/// Row from `workspace_volume_versions` (independent workspace/volume logical versions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgVolumeVersionRow {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub version_id: String,
    pub version_kind: String,
    pub ref_value: String,
    pub verified_durable: bool,
    pub summary_json: Option<Value>,
    pub created_by_user_id: Option<String>,
    pub created_at_ms: i64,
}

/// Input for recording a workspace/volume-native logical version reference.
#[derive(Debug, Clone)]
pub struct PgRecordVolumeVersion {
    pub tenant_id: String,
    pub project_id: String,
    pub workspace_id: String,
    pub version_id: String,
    pub version_kind: String,
    pub ref_value: String,
    pub verified_durable: bool,
    pub summary_json: Option<Value>,
    pub created_by_user_id: Option<String>,
}

fn map_vm_snapshot_row(r: &sqlx::postgres::PgRow) -> PgVmSnapshotRow {
    PgVmSnapshotRow {
        tenant_id: r.get("tenant_id"),
        project_id: r.get("project_id"),
        workspace_id: r.get("workspace_id"),
        vm_snapshot_id: r.get("vm_snapshot_id"),
        mode: r.get("mode"),
        backend: r.get("backend"),
        remote_status: r.get("remote_status"),
        attached_volume_ids_json: r.get("attached_volume_ids_json"),
        covers_external_volume: r.get("covers_external_volume"),
        expires_at_ms: r.get("expires_at_ms"),
        created_by_user_id: r.get("created_by_user_id"),
        created_at_ms: r.get("created_at_ms"),
    }
}

fn map_volume_version_row(r: &sqlx::postgres::PgRow) -> PgVolumeVersionRow {
    PgVolumeVersionRow {
        tenant_id: r.get("tenant_id"),
        project_id: r.get("project_id"),
        workspace_id: r.get("workspace_id"),
        version_id: r.get("version_id"),
        version_kind: r.get("version_kind"),
        ref_value: r.get("ref_value"),
        verified_durable: r.get("verified_durable"),
        summary_json: r.get("summary_json"),
        created_by_user_id: r.get("created_by_user_id"),
        created_at_ms: r.get("created_at_ms"),
    }
}

impl PgWorkspaceStore {
    pub async fn record_vm_snapshot(&self, req: PgRecordVmSnapshot) -> CoreResult<PgVmSnapshotRow> {
        let tenant_id = normalize_tenant(&req.tenant_id);
        let project_id = normalize_project(&req.project_id);
        let workspace_id = validate_ident(&req.workspace_id, "workspace_id")?;
        let vm_snapshot_id = validate_ident(&req.vm_snapshot_id, "vm_snapshot_id")?;

        let row = sqlx::query(
            "INSERT INTO workspace_vm_snapshots (
                tenant_id, project_id, workspace_id, vm_snapshot_id, mode, backend,
                remote_status, attached_volume_ids_json, covers_external_volume,
                expires_at_ms, created_by_user_id, created_at_ms
             ) VALUES (
                $1, $2, $3, $4, $5, $6,
                $7, $8, FALSE,
                $9, $10, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             )
             ON CONFLICT (tenant_id, project_id, workspace_id, vm_snapshot_id) DO UPDATE SET
                backend = COALESCE(EXCLUDED.backend, workspace_vm_snapshots.backend),
                remote_status = COALESCE(EXCLUDED.remote_status, workspace_vm_snapshots.remote_status),
                attached_volume_ids_json = EXCLUDED.attached_volume_ids_json,
                expires_at_ms = COALESCE(EXCLUDED.expires_at_ms, workspace_vm_snapshots.expires_at_ms)
             RETURNING tenant_id, project_id, workspace_id, vm_snapshot_id, mode, backend,
                       remote_status, attached_volume_ids_json, covers_external_volume,
                       expires_at_ms, created_by_user_id, created_at_ms",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(vm_snapshot_id)
        .bind(&req.mode)
        .bind(&req.backend)
        .bind(&req.remote_status)
        .bind(&req.attached_volume_ids_json)
        .bind(req.expires_at_ms)
        .bind(&req.created_by_user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg record vm snapshot: {e}")))?;

        Ok(map_vm_snapshot_row(&row))
    }

    pub async fn update_vm_snapshot_remote_status(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        vm_snapshot_id: &str,
        remote_status: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let res = sqlx::query(
            "UPDATE workspace_vm_snapshots
             SET remote_status = $5
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3 AND vm_snapshot_id = $4",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(vm_snapshot_id.trim())
        .bind(remote_status)
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg update vm snapshot remote_status: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn list_vm_snapshots(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<Vec<PgVmSnapshotRow>> {
        self.list_vm_snapshots_limited(tenant_id, project_id, workspace_id, 500)
            .await
    }

    pub async fn list_vm_snapshots_limited(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        limit: i64,
    ) -> CoreResult<Vec<PgVmSnapshotRow>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let capped = limit.clamp(1, 500);
        let rows = sqlx::query(
            "SELECT tenant_id, project_id, workspace_id, vm_snapshot_id, mode, backend,
                    remote_status, attached_volume_ids_json, covers_external_volume,
                    expires_at_ms, created_by_user_id, created_at_ms
             FROM workspace_vm_snapshots
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
             ORDER BY created_at_ms DESC
             LIMIT $4",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(capped)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list vm snapshots: {e}")))?;
        Ok(rows.iter().map(map_vm_snapshot_row).collect())
    }

    pub async fn delete_vm_snapshot(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        vm_snapshot_id: &str,
    ) -> CoreResult<bool> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let res = sqlx::query(
            "DELETE FROM workspace_vm_snapshots
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3 AND vm_snapshot_id = $4",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(vm_snapshot_id.trim())
        .execute(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg delete vm snapshot: {e}")))?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn record_volume_version(
        &self,
        req: PgRecordVolumeVersion,
    ) -> CoreResult<PgVolumeVersionRow> {
        let tenant_id = normalize_tenant(&req.tenant_id);
        let project_id = normalize_project(&req.project_id);
        let workspace_id = validate_ident(&req.workspace_id, "workspace_id")?;
        let version_id = validate_ident(&req.version_id, "version_id")?;
        let ref_value = validate_ident(&req.ref_value, "ref_value")?;

        let row = sqlx::query(
            "INSERT INTO workspace_volume_versions (
                tenant_id, project_id, workspace_id, version_id, version_kind, ref_value,
                verified_durable, summary_json, created_by_user_id, created_at_ms
             ) VALUES (
                $1, $2, $3, $4, $5, $6,
                $7, $8, $9, floor(extract(epoch FROM clock_timestamp()) * 1000)::bigint
             )
             ON CONFLICT (tenant_id, project_id, workspace_id, version_id) DO UPDATE SET
                verified_durable = EXCLUDED.verified_durable,
                summary_json = COALESCE(EXCLUDED.summary_json, workspace_volume_versions.summary_json)
             RETURNING tenant_id, project_id, workspace_id, version_id, version_kind, ref_value,
                       verified_durable, summary_json, created_by_user_id, created_at_ms",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id)
        .bind(version_id)
        .bind(&req.version_kind)
        .bind(ref_value)
        .bind(req.verified_durable)
        .bind(&req.summary_json)
        .bind(&req.created_by_user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg record volume version: {e}")))?;

        Ok(map_volume_version_row(&row))
    }

    pub async fn list_volume_versions(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
    ) -> CoreResult<Vec<PgVolumeVersionRow>> {
        self.list_volume_versions_limited(tenant_id, project_id, workspace_id, 500)
            .await
    }

    pub async fn list_volume_versions_limited(
        &self,
        tenant_id: &str,
        project_id: &str,
        workspace_id: &str,
        limit: i64,
    ) -> CoreResult<Vec<PgVolumeVersionRow>> {
        let tenant_id = normalize_tenant(tenant_id);
        let project_id = normalize_project(project_id);
        let capped = limit.clamp(1, 500);
        let rows = sqlx::query(
            "SELECT tenant_id, project_id, workspace_id, version_id, version_kind, ref_value,
                    verified_durable, summary_json, created_by_user_id, created_at_ms
             FROM workspace_volume_versions
             WHERE tenant_id = $1 AND project_id = $2 AND workspace_id = $3
             ORDER BY created_at_ms DESC
             LIMIT $4",
        )
        .bind(&tenant_id)
        .bind(&project_id)
        .bind(workspace_id.trim())
        .bind(capped)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| CoreError::Storage(format!("pg list volume versions: {e}")))?;
        Ok(rows.iter().map(map_volume_version_row).collect())
    }
}
