//! Decision D-2 multi-cluster observability & PlatformSuperadmin-only Host write forwarding:
//! - `GET /admin/api/v1/clusters/{ns}/{name}/plugins` (RFC 0001 shared-PG read aggregation)
//! - `GET /admin/api/v1/clusters/{ns}/{name}/workspaces` (RFC 0002 shared-PG read aggregation)
//! - `POST /admin/api/v1/clusters/{ns}/{name}/plugins/forward` (STRICTLY PlatformSuperadmin ONLY)
//! - `POST /admin/api/v1/clusters/{ns}/{name}/workspaces/{workspace_id}/recover` (STRICTLY PlatformSuperadmin ONLY)

use agistack_admin_contracts::{
    ClusterPluginSyncOverviewDto, ClusterWorkspacesOverviewDto, ForwardHostPluginWriteRequest,
    ForwardHostWorkspaceRecoverRequest, HostForwardResponseDto, PlatformAuditAccessKind,
};
use axum::extract::{Extension, Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::auth::{
    require_namespace_scope, require_superadmin, AdminPrincipal, AuditTarget, RequestTraceId,
};
use crate::error::{AdminError, AdminResult};
use crate::operator_port::{validate_k8s_name, validate_safe_path_segment};
use crate::state::{AppState, AuditDetails};

#[derive(Debug, Deserialize, Default)]
pub struct PluginOverviewQuery {
    pub project_id: Option<String>,
    pub profile_name: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct WorkspaceOverviewQuery {
    pub project_id: Option<String>,
    pub tenant_id: Option<String>,
}

/// `GET /admin/api/v1/clusters/{ns}/{name}/plugins` (RFC 0001 read-only PG aggregation)
pub async fn cluster_plugins(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Query(query): Query<PluginOverviewQuery>,
) -> AdminResult<Json<ClusterPluginSyncOverviewDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        AuditTarget {
            action: "admin.clusters.plugins.read",
            resource_type: "cluster_plugins",
            resource_id: &target_ref,
            target_tenant_id: None,
        },
        PlatformAuditAccessKind::Read,
    )
    .await?;

    let project_id = query
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.pg_project_id);
    let profile_name = query
        .profile_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("cloud");

    let overview = state
        .observability_reader
        .read_plugin_sync_overview(&ns, &name, project_id, profile_name)
        .await?;

    Ok(Json(overview))
}

/// `GET /admin/api/v1/clusters/{ns}/{name}/workspaces` (RFC 0002 read-only PG aggregation)
pub async fn cluster_workspaces(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Query(query): Query<WorkspaceOverviewQuery>,
) -> AdminResult<Json<ClusterWorkspacesOverviewDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        AuditTarget {
            action: "admin.clusters.workspaces.read",
            resource_type: "cluster_workspaces",
            resource_id: &target_ref,
            target_tenant_id: query.tenant_id.as_deref(),
        },
        PlatformAuditAccessKind::Read,
    )
    .await?;

    let project_id = query
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.pg_project_id);

    let bindings = state.auth_store.list_cluster_bindings().await?;
    let bound: Vec<String> = bindings
        .into_iter()
        .filter(|b| b.cluster_namespace == ns && b.cluster_name == name)
        .map(|b| b.tenant_id)
        .collect();
    let tenant_filter: Option<Vec<String>> = match query
        .tenant_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(requested) => {
            if bound.is_empty() || bound.iter().any(|b| b == requested) {
                Some(vec![requested.to_string()])
            } else {
                Some(Vec::new())
            }
        }
        None => {
            if bound.is_empty() {
                None
            } else {
                Some(bound)
            }
        }
    };

    let overview = state
        .observability_reader
        .read_workspaces_overview(&ns, &name, project_id, tenant_filter.as_deref())
        .await?;

    Ok(Json(overview))
}

/// `POST /admin/api/v1/clusters/{ns}/{name}/plugins/forward`
///
/// Decision D-2: STRICTLY `PlatformSuperadmin` ONLY, forwarding strictly the caller's own
/// verified admin bearer token (ZERO god-credentials, ZERO static service tokens).
pub async fn forward_plugin_write(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<ForwardHostPluginWriteRequest>,
) -> AdminResult<Json<HostForwardResponseDto>> {
    let target_ref_raw = format!("{ns}/{name}");
    let target_raw = AuditTarget {
        action: "admin.host.plugins.forward",
        resource_type: "host_plugin_write",
        resource_id: &target_ref_raw,
        target_tenant_id: None,
    };

    require_superadmin(&state, &principal, &trace_id.0, target_raw).await?;
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    let target = AuditTarget {
        action: "admin.host.plugins.forward",
        resource_type: "host_plugin_write",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;

    state
        .operator_port
        .get_cluster(&ns, &name)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("cluster '{target_ref}' not found")))?;

    let resp = state
        .host_forward_client
        .forward_plugin_write(&ns, &name, &principal.raw_bearer_token, &trace_id.0, &req)
        .await?;

    state.metrics.inc_host_forward();
    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "method": req.method,
                "path": req.path,
                "upstream_status": resp.upstream_status,
            })),
        )
        .await;

    Ok(Json(resp))
}

/// `POST /admin/api/v1/clusters/{ns}/{name}/workspaces/{workspace_id}/recover`
///
/// Decision D-2: STRICTLY `PlatformSuperadmin` ONLY, forwarding strictly the caller's own
/// verified admin bearer token (ZERO god-credentials, ZERO static service tokens).
pub async fn forward_workspace_recover(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name, workspace_id)): Path<(String, String, String)>,
    Json(req): Json<ForwardHostWorkspaceRecoverRequest>,
) -> AdminResult<Json<HostForwardResponseDto>> {
    let target_ref_raw = format!("{ns}/{name}/workspaces/{workspace_id}");
    let target_raw = AuditTarget {
        action: "admin.host.workspaces.recover",
        resource_type: "host_workspace_recover",
        resource_id: &target_ref_raw,
        target_tenant_id: Some(&req.tenant_id),
    };

    require_superadmin(&state, &principal, &trace_id.0, target_raw).await?;
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let workspace_id = validate_safe_path_segment(&workspace_id, "workspace_id")?;
    let target_ref = format!("{ns}/{name}/workspaces/{workspace_id}");
    let target = AuditTarget {
        action: "admin.host.workspaces.recover",
        resource_type: "host_workspace_recover",
        resource_id: &target_ref,
        target_tenant_id: Some(&req.tenant_id),
    };
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;

    state
        .operator_port
        .get_cluster(&ns, &name)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("cluster '{ns}/{name}' not found")))?;

    let resp = state
        .host_forward_client
        .forward_workspace_recover(
            &ns,
            &name,
            &workspace_id,
            &principal.raw_bearer_token,
            &trace_id.0,
            &req,
        )
        .await?;

    state.metrics.inc_host_forward();
    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "workspace_id": workspace_id,
                "tenant_id": req.tenant_id,
                "reason": req.reason,
                "upstream_status": resp.upstream_status,
            })),
        )
        .await;

    Ok(Json(resp))
}
