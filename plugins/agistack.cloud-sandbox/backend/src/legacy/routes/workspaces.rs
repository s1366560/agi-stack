//! Scoped workspace HTTP routes for `agistack.cloud-sandbox` (`/api/v1/p/agistack.cloud-sandbox/workspaces*`).
//!
//! Strictly enforces actor-scoped tenant/project/owner ACLs, separates VM snapshots
//! (`covers_external_volume = false`) from external volume logical versions, enforces
//! platform-superadmin audited recovery for `reconciling` workspaces, and executes
//! 3-phase safe volume deletion (RFC 0002 Stage 5).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agistack_cloud_sandbox_contracts::{
    CloudWorkspaceDetailDto, CloudWorkspaceDto, CloudWorkspaceListResponse,
    CloudWorkspaceVmSnapshotDto, CloudWorkspaceVolumeVersionDto, CreateWorkspaceVmSnapshotRequest,
    DeleteWorkspaceResponse, RecordWorkspaceVolumeVersionRequest, RecoverWorkspaceRequest,
};
use agistack_plugin_sdk::native::{
    route_handler, PluginHttpRequest, PluginHttpResponse, RuntimeResult, ScopedHostApi,
};
use agistack_sandbox_provider::{
    RecordCoordinatedVolumeVersionSpec, VmSnapshotCreateSpec, VmSnapshotMode,
    WorkspaceActorContext, WorkspaceCoordinationPort, WorkspaceRecord, WorkspaceVmSnapshotRecord,
    WorkspaceVolumeVersionRecord,
};
use serde_json::json;

use super::{json_err, provider_err_response};
use crate::legacy::plugin::CloudSandboxState;

const DEFAULT_LIST_LIMIT: i64 = 100;
const MAX_LIST_LIMIT: i64 = 500;
const ALLOWED_VERSION_KINDS: [&str; 3] =
    ["git_commit", "storage_native_clone", "backup_checkpoint"];

static VERSION_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn generate_version_id() -> String {
    let ts = now_epoch_ms().max(0);
    let seq = VERSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("ver-{ts}-{seq}")
}

fn parse_limit(req: &PluginHttpRequest) -> i64 {
    req.query
        .get("limit")
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .map(|n| n.clamp(1, MAX_LIST_LIMIT))
        .unwrap_or(DEFAULT_LIST_LIMIT)
}

fn validate_scope_ident(raw: &str, label: &str) -> Result<String, PluginHttpResponse> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(json_err(
            400,
            format!("invalid {label}: must be 1..=128 printable characters"),
        ));
    }
    Ok(trimmed.to_string())
}

fn resolve_actor(
    req: &PluginHttpRequest,
    default_project_id: &str,
    body_tenant_override: Option<&str>,
) -> Result<WorkspaceActorContext, PluginHttpResponse> {
    let is_platform_superadmin = req.principal.is_platform_superadmin();
    let is_tenant_admin = matches!(req.principal.role.as_str(), "owner" | "admin");
    let principal_tenant = {
        let t = req.principal.tenant_id.trim();
        if t.is_empty() {
            "default".to_string()
        } else {
            t.to_string()
        }
    };

    // C2: Bind project_id strictly to coord.default_project_id() for non-superadmin callers;
    // reject explicit mismatched project_id query/header fail-closed with 403 Forbidden.
    let requested_project = req
        .query
        .get("project_id")
        .or_else(|| req.headers.get("x-agistack-project-id"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let project_id = match requested_project {
        Some(raw) if is_platform_superadmin => validate_scope_ident(raw, "project_id")?,
        Some(raw) if raw != default_project_id => {
            return Err(json_err(
                403,
                "cross-project workspace access requires platform superadmin role",
            ));
        }
        _ => default_project_id.to_string(),
    };

    // M4: Honor explicit tenant_id override strictly for platform superadmin callers;
    // reject mismatched tenant_id for non-superadmin callers with 403 Forbidden.
    let requested_tenant = body_tenant_override
        .or_else(|| req.query.get("tenant_id").map(String::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tenant_id = match requested_tenant {
        Some(raw) if is_platform_superadmin => validate_scope_ident(raw, "tenant_id")?,
        Some(raw) if raw != principal_tenant => {
            return Err(json_err(
                403,
                "cross-tenant workspace access requires platform superadmin role",
            ));
        }
        _ => principal_tenant,
    };

    Ok(WorkspaceActorContext {
        tenant_id,
        project_id,
        user_id: req.principal.user_id.clone(),
        is_tenant_admin,
        is_platform_superadmin,
    })
}

fn map_workspace_dto(ws: WorkspaceRecord, gc_pending: bool) -> CloudWorkspaceDto {
    let effective_gc = gc_pending || ws.lifecycle_state == "deleting";
    CloudWorkspaceDto {
        workspace_id: ws.workspace_id,
        tenant_id: ws.tenant_id,
        project_id: ws.project_id,
        owner_user_id: ws.owner_user_id,
        name: ws.name,
        visibility: ws.visibility,
        provider_id: ws.provider_id,
        persistence_mode: ws.persistence_mode,
        cube_volume_id: ws.cube_volume_id,
        volume_driver: ws.volume_driver,
        mount_path: ws.mount_path,
        writeback_mode: ws.writeback_mode,
        active_sandbox_id: ws.active_sandbox_id,
        active_sandbox_state: ws.active_sandbox_state,
        active_sandbox_backend: ws.active_sandbox_backend,
        active_pause_snapshot_id: ws.active_pause_snapshot_id,
        active_pause_remote_status: ws.active_pause_remote_status,
        pending_create_intent_id: ws.pending_create_intent_id,
        lifecycle_state: ws.lifecycle_state,
        persistence_status: ws.persistence_status,
        quota_max_bytes: ws.quota_max_bytes,
        gc_pending: effective_gc,
        created_at_ms: ws.created_at_ms,
        updated_at_ms: ws.updated_at_ms,
    }
}

fn normalize_snapshot_remote_status(raw: Option<&str>, backend: Option<&str>) -> String {
    if backend.is_some_and(|b| b.eq_ignore_ascii_case("xfs")) {
        return "local_only".to_string();
    }
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("pending") => "pending".to_string(),
        Some("inprogress") | Some("in_progress") | Some("uploading") => "inprogress".to_string(),
        Some("ready") => "ready".to_string(),
        Some("failed") | Some("error") => "failed".to_string(),
        _ => "local_only".to_string(),
    }
}

fn map_vm_snapshot_dto(rec: WorkspaceVmSnapshotRecord) -> CloudWorkspaceVmSnapshotDto {
    let remote_status =
        normalize_snapshot_remote_status(rec.remote_status.as_deref(), rec.backend.as_deref());
    let cross_node_ready = remote_status == "ready"
        && !rec
            .backend
            .as_deref()
            .is_some_and(|b| b.eq_ignore_ascii_case("xfs"));
    let attached_volume_ids = rec
        .attached_volume_ids_json
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    CloudWorkspaceVmSnapshotDto {
        vm_snapshot_id: rec.vm_snapshot_id,
        workspace_id: rec.workspace_id,
        mode: rec.mode,
        backend: rec.backend,
        remote_status,
        attached_volume_ids,
        // Hard invariant: VM snapshots never cover external persistent volumes.
        covers_external_volume: false,
        cross_node_ready,
        expires_at_ms: rec.expires_at_ms,
        created_by_user_id: rec.created_by_user_id,
        created_at_ms: rec.created_at_ms,
    }
}

fn map_volume_version_dto(rec: WorkspaceVolumeVersionRecord) -> CloudWorkspaceVolumeVersionDto {
    CloudWorkspaceVolumeVersionDto {
        version_id: rec.version_id,
        workspace_id: rec.workspace_id,
        version_kind: rec.version_kind,
        ref_value: rec.ref_value,
        verified_durable: rec.verified_durable,
        summary: rec.summary_json,
        created_by_user_id: rec.created_by_user_id,
        created_at_ms: rec.created_at_ms,
    }
}

async fn resolve_gc_pending(
    coord: &Arc<dyn WorkspaceCoordinationPort>,
    ws: &WorkspaceRecord,
) -> bool {
    if ws.lifecycle_state == "deleting" {
        return true;
    }
    coord
        .get_volume_gc_entry(&ws.tenant_id, &ws.project_id, &ws.workspace_id)
        .await
        .ok()
        .flatten()
        .is_some()
}

fn parse_snapshot_mode(raw: Option<&str>) -> Result<VmSnapshotMode, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(VmSnapshotMode::Full),
        Some(v) if v.eq_ignore_ascii_case("full") => Ok(VmSnapshotMode::Full),
        Some(v) if v.eq_ignore_ascii_case("fs-only") || v.eq_ignore_ascii_case("fs_only") => {
            Ok(VmSnapshotMode::FsOnly)
        }
        Some(other) => Err(format!(
            "invalid VM snapshot mode '{other}'; expected 'full' or 'fs-only'"
        )),
    }
}

fn validate_non_empty_ident(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return Err(format!(
            "invalid {label}: must be non-empty and <= 256 printable chars"
        ));
    }
    Ok(trimmed.to_string())
}

pub(super) fn register_workspace_routes(
    host: &ScopedHostApi,
    shared: &Arc<CloudSandboxState>,
) -> RuntimeResult<()> {
    // GET /workspaces
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "GET",
            "/workspaces",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return PluginHttpResponse::ok_json(&CloudWorkspaceListResponse {
                            coordinated: false,
                            workspaces: Vec::new(),
                        });
                    };
                    let actor = match resolve_actor(&req, coord.default_project_id(), None) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    let limit = parse_limit(&req);
                    let rows = match coord.list_workspaces_for_actor(&actor, limit).await {
                        Ok(rows) => rows,
                        Err(e) => return provider_err_response(e),
                    };
                    let mut workspaces = Vec::with_capacity(rows.len());
                    for ws in rows {
                        let gc_pending = resolve_gc_pending(&coord, &ws).await;
                        workspaces.push(map_workspace_dto(ws, gc_pending));
                    }
                    PluginHttpResponse::ok_json(&CloudWorkspaceListResponse {
                        coordinated: true,
                        workspaces,
                    })
                }
            }),
        )?;
    }

    // GET /workspaces/{workspace_id}
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "GET",
            "/workspaces/{workspace_id}",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return json_err(404, "workspace coordination is not enabled");
                    };
                    let workspace_id = req
                        .path_params
                        .get("workspace_id")
                        .cloned()
                        .unwrap_or_default();
                    let actor = match resolve_actor(&req, coord.default_project_id(), None) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    let ws = match coord.get_workspace_for_actor(&actor, &workspace_id).await {
                        Ok(Some(ws)) => ws,
                        Ok(None) => return json_err(404, "workspace not found"),
                        Err(e) => return provider_err_response(e),
                    };
                    let gc_pending = resolve_gc_pending(&coord, &ws).await;
                    let snaps = match coord
                        .list_vm_snapshots(&ws.tenant_id, &ws.project_id, &ws.workspace_id, 100)
                        .await
                    {
                        Ok(rows) => rows.into_iter().map(map_vm_snapshot_dto).collect(),
                        Err(e) => return provider_err_response(e),
                    };
                    let versions = match coord
                        .list_volume_versions(&ws.tenant_id, &ws.project_id, &ws.workspace_id, 100)
                        .await
                    {
                        Ok(rows) => rows.into_iter().map(map_volume_version_dto).collect(),
                        Err(e) => return provider_err_response(e),
                    };
                    PluginHttpResponse::ok_json(&CloudWorkspaceDetailDto {
                        workspace: map_workspace_dto(ws, gc_pending),
                        vm_snapshots: snaps,
                        volume_versions: versions,
                    })
                }
            }),
        )?;
    }

    // GET /workspaces/{workspace_id}/snapshots
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "GET",
            "/workspaces/{workspace_id}/snapshots",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return json_err(404, "workspace coordination is not enabled");
                    };
                    let workspace_id = req
                        .path_params
                        .get("workspace_id")
                        .cloned()
                        .unwrap_or_default();
                    let actor = match resolve_actor(&req, coord.default_project_id(), None) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    let ws = match coord.get_workspace_for_actor(&actor, &workspace_id).await {
                        Ok(Some(ws)) => ws,
                        Ok(None) => return json_err(404, "workspace not found"),
                        Err(e) => return provider_err_response(e),
                    };
                    let limit = parse_limit(&req);
                    match coord
                        .list_vm_snapshots(&ws.tenant_id, &ws.project_id, &ws.workspace_id, limit)
                        .await
                    {
                        Ok(rows) => {
                            let snapshots: Vec<CloudWorkspaceVmSnapshotDto> =
                                rows.into_iter().map(map_vm_snapshot_dto).collect();
                            PluginHttpResponse::ok_json(&json!({
                                "workspace_id": ws.workspace_id,
                                "covers_external_volume": false,
                                "vm_snapshots": snapshots,
                            }))
                        }
                        Err(e) => provider_err_response(e),
                    }
                }
            }),
        )?;
    }

    // POST /workspaces/{workspace_id}/snapshots
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "POST",
            "/workspaces/{workspace_id}/snapshots",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return json_err(501, "workspace coordination is not enabled");
                    };
                    let workspace_id = req
                        .path_params
                        .get("workspace_id")
                        .cloned()
                        .unwrap_or_default();
                    let body: CreateWorkspaceVmSnapshotRequest = if req.body.is_empty() {
                        CreateWorkspaceVmSnapshotRequest::default()
                    } else {
                        match serde_json::from_slice(&req.body) {
                            Ok(v) => v,
                            Err(e) => {
                                return json_err(400, format!("invalid vm snapshot request: {e}"));
                            }
                        }
                    };
                    let mode = match parse_snapshot_mode(body.mode.as_deref()) {
                        Ok(m) => m,
                        Err(msg) => return json_err(400, msg),
                    };
                    let actor = match resolve_actor(&req, coord.default_project_id(), None) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    let spec = VmSnapshotCreateSpec {
                        name: body.name,
                        ttl_seconds: body.ttl_seconds,
                        mode,
                    };
                    match st
                        .manager
                        .create_coordinated_workspace_vm_snapshot(&actor, &workspace_id, spec)
                        .await
                    {
                        Ok(outcome) => {
                            let mut dto = map_vm_snapshot_dto(outcome.snapshot);
                            dto.cross_node_ready = outcome.cross_node_ready;
                            PluginHttpResponse::json(201, &dto)
                        }
                        Err(e) => provider_err_response(e),
                    }
                }
            }),
        )?;
    }

    // GET /workspaces/{workspace_id}/versions
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "GET",
            "/workspaces/{workspace_id}/versions",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return json_err(404, "workspace coordination is not enabled");
                    };
                    let workspace_id = req
                        .path_params
                        .get("workspace_id")
                        .cloned()
                        .unwrap_or_default();
                    let actor = match resolve_actor(&req, coord.default_project_id(), None) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    let ws = match coord.get_workspace_for_actor(&actor, &workspace_id).await {
                        Ok(Some(ws)) => ws,
                        Ok(None) => return json_err(404, "workspace not found"),
                        Err(e) => return provider_err_response(e),
                    };
                    let limit = parse_limit(&req);
                    match coord
                        .list_volume_versions(
                            &ws.tenant_id,
                            &ws.project_id,
                            &ws.workspace_id,
                            limit,
                        )
                        .await
                    {
                        Ok(rows) => {
                            let versions: Vec<CloudWorkspaceVolumeVersionDto> =
                                rows.into_iter().map(map_volume_version_dto).collect();
                            PluginHttpResponse::ok_json(&json!({
                                "workspace_id": ws.workspace_id,
                                "volume_versions": versions,
                            }))
                        }
                        Err(e) => provider_err_response(e),
                    }
                }
            }),
        )?;
    }

    // POST /workspaces/{workspace_id}/versions
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "POST",
            "/workspaces/{workspace_id}/versions",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return json_err(501, "workspace coordination is not enabled");
                    };
                    let workspace_id = req
                        .path_params
                        .get("workspace_id")
                        .cloned()
                        .unwrap_or_default();
                    let body: RecordWorkspaceVolumeVersionRequest =
                        match serde_json::from_slice(&req.body) {
                            Ok(v) => v,
                            Err(e) => {
                                return json_err(
                                    400,
                                    format!("invalid volume version payload: {e}"),
                                );
                            }
                        };
                    let kind = body.version_kind.trim().to_ascii_lowercase();
                    if !ALLOWED_VERSION_KINDS.contains(&kind.as_str()) {
                        return json_err(
                            400,
                            format!(
                                "invalid version_kind '{kind}'; expected one of git_commit, storage_native_clone, or backup_checkpoint"
                            ),
                        );
                    }
                    let ref_value = match validate_non_empty_ident(&body.ref_value, "ref_value") {
                        Ok(v) => v,
                        Err(msg) => return json_err(400, msg),
                    };
                    let version_id = match body.version_id.as_deref() {
                        Some(raw) if !raw.trim().is_empty() => {
                            match validate_non_empty_ident(raw, "version_id") {
                                Ok(v) => v,
                                Err(msg) => return json_err(400, msg),
                            }
                        }
                        _ => generate_version_id(),
                    };
                    let actor = match resolve_actor(&req, coord.default_project_id(), None) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    let spec = RecordCoordinatedVolumeVersionSpec {
                        version_id,
                        version_kind: kind,
                        ref_value,
                        verified_durable: body.verified_durable,
                        summary_json: body.summary,
                    };
                    match st
                        .manager
                        .record_coordinated_workspace_volume_version(&actor, &workspace_id, spec)
                        .await
                    {
                        Ok(record) => PluginHttpResponse::json(201, &map_volume_version_dto(record)),
                        Err(e) => provider_err_response(e),
                    }
                }
            }),
        )?;
    }

    // POST /workspaces/{workspace_id}/recover
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "POST",
            "/workspaces/{workspace_id}/recover",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    if !req.principal.is_platform_superadmin() {
                        return json_err(
                            403,
                            "platform superadmin role is required to recover a reconciling workspace",
                        );
                    }
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return json_err(501, "workspace coordination is not enabled");
                    };
                    let workspace_id = req
                        .path_params
                        .get("workspace_id")
                        .cloned()
                        .unwrap_or_default();
                    let body: RecoverWorkspaceRequest = match serde_json::from_slice(&req.body) {
                        Ok(v) => v,
                        Err(e) => {
                            return json_err(400, format!("invalid recovery payload: {e}"));
                        }
                    };
                    let actor = match resolve_actor(
                        &req,
                        coord.default_project_id(),
                        body.tenant_id.as_deref(),
                    ) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    match st
                        .manager
                        .admin_recover_reconciling_workspace(
                            &actor,
                            &workspace_id,
                            &body.reason,
                            body.confirm_cube_master_checked,
                        )
                        .await
                    {
                        Ok(outcome) => PluginHttpResponse::ok_json(&json!({
                            "ok": true,
                            "workspace_id": outcome.workspace_id,
                            "previous_intent_id": outcome.previous_intent_id,
                            "lifecycle_state": outcome.lifecycle_state,
                            "recovered": outcome.recovered,
                        })),
                        Err(e) => provider_err_response(e),
                    }
                }
            }),
        )?;
    }

    // DELETE /workspaces/{workspace_id}
    {
        let st = Arc::clone(shared);
        host.routes_register(
            "DELETE",
            "/workspaces/{workspace_id}",
            route_handler(move |req| {
                let st = Arc::clone(&st);
                async move {
                    let Some(coord) = st.manager.workspace_coordinator() else {
                        return json_err(501, "workspace coordination is not enabled");
                    };
                    let workspace_id = req
                        .path_params
                        .get("workspace_id")
                        .cloned()
                        .unwrap_or_default();
                    let actor = match resolve_actor(&req, coord.default_project_id(), None) {
                        Ok(a) => a,
                        Err(resp) => return resp,
                    };
                    match st
                        .manager
                        .delete_coordinated_workspace(&actor, &workspace_id)
                        .await
                    {
                        Ok(outcome) => {
                            let status = if outcome.gc_pending { 202 } else { 200 };
                            let resp = DeleteWorkspaceResponse {
                                ok: true,
                                workspace_id: outcome.workspace_id,
                                lifecycle_state: outcome.lifecycle_state,
                                gc_pending: outcome.gc_pending,
                                destroyed_sandbox_ids: outcome.destroyed_sandbox_ids,
                                message: outcome.message,
                            };
                            PluginHttpResponse::json(status, &resp)
                        }
                        Err(e) => provider_err_response(e),
                    }
                }
            }),
        )?;
    }

    Ok(())
}

#[cfg(test)]
#[path = "workspaces_tests.rs"]
mod tests;
