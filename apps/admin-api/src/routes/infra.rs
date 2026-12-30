//! Declarative Kubernetes Operator control routes:
//! - `GET /operator/status`
//! - `GET /clusters`, `GET /clusters/{ns}/{name}`
//! - `PATCH /clusters/{ns}/{name}/spec` (allowlisted fields only)
//! - `POST /clusters/{ns}/{name}/maintenance` (double-confirmed)
//! - `POST /clusters/{ns}/{name}/backups`
//! - `POST /clusters/{ns}/{name}/restores` (double-confirmed)
//! - `GET/POST /cubesandbox-deployments`, `GET/PATCH/DELETE /cubesandbox-deployments/{ns}/{name}`
//! - `DELETE /clusters/{ns}/{name}/cubesandbox/{cs_name}` (alias, double-confirmed)

use agistack_admin_contracts::{
    ClusterDetailDto, ClusterMaintenanceRequest, ClusterOverviewDto, ConfirmSubmissionDto,
    CreateCubeSandboxDeploymentRequest, CubeSandboxDeploymentDto, DeclarativeActionReceiptDto,
    OperatorStatusDto, PatchClusterSpecRequest, PlatformAuditAccessKind, TriggerBackupRequest,
    TriggerRestoreRequest, UpdateCubeSandboxDeploymentRequest,
};
use axum::extract::{Extension, Path, State};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::auth::{
    require_namespace_scope, require_operator_or_superadmin, AdminPrincipal, AuditTarget,
    RequestTraceId,
};
use crate::error::{AdminError, AdminResult};
use crate::operator_port::{
    validate_cluster_spec_patch, validate_create_cubesandbox, validate_cubesandbox_d1,
    validate_k8s_name,
};
use crate::state::{AppState, AuditDetails, ConfirmRedeemRequest};

/// Accepts either a flat `ConfirmSubmissionDto` or `{ "confirm": ConfirmSubmissionDto }`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ConfirmBody {
    Wrapped { confirm: ConfirmSubmissionDto },
    Direct(ConfirmSubmissionDto),
}

impl ConfirmBody {
    pub fn into_submission(self) -> ConfirmSubmissionDto {
        match self {
            Self::Wrapped { confirm } => confirm,
            Self::Direct(c) => c,
        }
    }
}

/// `GET /admin/api/v1/operator/status`
pub async fn operator_status(
    State(state): State<AppState>,
) -> AdminResult<Json<OperatorStatusDto>> {
    let status = state.operator_port.operator_status().await?;
    Ok(Json(status))
}

/// `GET /admin/api/v1/clusters`
pub async fn list_clusters(
    State(state): State<AppState>,
    Extension(principal): Extension<AdminPrincipal>,
) -> AdminResult<Json<Vec<ClusterOverviewDto>>> {
    let ns_filter = principal.effective_namespace_filter(state.watch_namespace.as_deref());
    let mut clusters = state
        .operator_port
        .list_clusters(ns_filter.as_deref())
        .await?;
    let bindings = state.auth_store.list_cluster_bindings().await?;
    for c in &mut clusters {
        c.bound_tenant_count = bindings
            .iter()
            .filter(|b| b.cluster_namespace == c.namespace && b.cluster_name == c.name)
            .count() as u64;
    }
    Ok(Json(clusters))
}

/// `GET /admin/api/v1/clusters/{ns}/{name}`
pub async fn get_cluster(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
) -> AdminResult<Json<ClusterDetailDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        AuditTarget {
            action: "admin.clusters.get",
            resource_type: "agistack_cluster",
            resource_id: &target_ref,
            target_tenant_id: None,
        },
        PlatformAuditAccessKind::Read,
    )
    .await?;

    let mut overview = state
        .operator_port
        .get_cluster(&ns, &name)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("cluster '{target_ref}' not found")))?;

    let bindings = state.auth_store.list_cluster_bindings().await?;
    let bound_tenant_ids: Vec<String> = bindings
        .into_iter()
        .filter(|b| b.cluster_namespace == ns && b.cluster_name == name)
        .map(|b| b.tenant_id)
        .collect();
    overview.bound_tenant_count = bound_tenant_ids.len() as u64;

    let (pods, backups, restores, host_metrics) = tokio::join!(
        state.operator_port.list_cluster_pods(&ns, &name),
        state.operator_port.list_backups(&ns, &name),
        state.operator_port.list_restores(&ns, &name),
        state.host_metrics_scraper.scrape_cluster_host(&ns, &name),
    );

    Ok(Json(ClusterDetailDto {
        overview,
        pods: pods.unwrap_or_default(),
        backups: backups.unwrap_or_default(),
        restores: restores.unwrap_or_default(),
        bound_tenant_ids,
        host_metrics_freshness: host_metrics.freshness,
        active_ws_connections: host_metrics.active_ws_connections,
        active_sse_connections: host_metrics.active_sse_connections,
        active_plugins: host_metrics.active_plugins,
        host_metrics_error: host_metrics.error,
    }))
}

/// `PATCH /admin/api/v1/clusters/{ns}/{name}/spec`
pub async fn patch_cluster_spec(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<PatchClusterSpecRequest>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    let target = AuditTarget {
        action: "cluster.spec_update",
        resource_type: "agistack_cluster",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;
    validate_cluster_spec_patch(&req)?;
    state
        .operator_port
        .get_cluster(&ns, &name)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("cluster '{target_ref}' not found")))?;

    let high_risk =
        req.image_tag.is_some() || req.image_digest.is_some() || req.replicas == Some(0);
    if high_risk || req.confirm.is_some() {
        let submission = req.confirm.as_ref().ok_or_else(|| {
            AdminError::BadRequest(
                "double-confirmation is required for cluster image upgrades/downgrades or scale-to-zero"
                    .into(),
            )
        })?;
        let payload = json!({
            "replicas": req.replicas,
            "autoscaling_enabled": req.autoscaling_enabled,
            "min_replicas": req.min_replicas,
            "max_replicas": req.max_replicas,
            "image_tag": req.image_tag,
            "image_digest": req.image_digest,
        });
        state
            .redeem_confirmation(
                &principal,
                ConfirmRedeemRequest {
                    trace_id: &trace_id.0,
                    action: "cluster.spec_update",
                    resource_type: "agistack_cluster",
                    target_ref: &target_ref,
                    target_tenant_id: None,
                    payload: &payload,
                },
                submission,
            )
            .await?;
    }

    let receipt = state
        .operator_port
        .patch_cluster_spec(&ns, &name, &req)
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "request_id": receipt.request_id,
                "replicas": req.replicas,
                "autoscaling_enabled": req.autoscaling_enabled,
                "image_tag": req.image_tag,
                "image_digest": req.image_digest,
            })),
        )
        .await;

    Ok(Json(receipt))
}

/// `POST /admin/api/v1/clusters/{ns}/{name}/maintenance` (double-confirmed)
pub async fn cluster_maintenance(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<ClusterMaintenanceRequest>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    let target = AuditTarget {
        action: "cluster.maintenance",
        resource_type: "agistack_cluster",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;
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

    let payload = json!({
        "paused": req.paused,
        "force_resume_token": req.force_resume_token,
    });
    state
        .redeem_confirmation(
            &principal,
            ConfirmRedeemRequest {
                trace_id: &trace_id.0,
                action: "cluster.maintenance",
                resource_type: "agistack_cluster",
                target_ref: &target_ref,
                target_tenant_id: None,
                payload: &payload,
            },
            &req.confirm,
        )
        .await?;

    let receipt = state
        .operator_port
        .set_cluster_maintenance(&ns, &name, &req)
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "request_id": receipt.request_id,
                "paused": req.paused,
            })),
        )
        .await;

    Ok(Json(receipt))
}

/// `POST /admin/api/v1/clusters/{ns}/{name}/backups`
pub async fn trigger_backup(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<TriggerBackupRequest>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    let target = AuditTarget {
        action: "cluster.backup",
        resource_type: "agistack_backup",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;

    if req.idempotency_key.trim().is_empty() {
        return Err(AdminError::BadRequest(
            "idempotency_key is required for backup creation".into(),
        ));
    }
    if let Some(custom_name) = req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        validate_k8s_name(custom_name, "name")?;
    }

    let receipt = state.operator_port.create_backup(&ns, &name, &req).await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "request_id": receipt.request_id,
                "backup_name": receipt.name,
                "include_s3_artifacts": req.include_s3_artifacts,
            })),
        )
        .await;

    Ok(Json(receipt))
}

/// `POST /admin/api/v1/clusters/{ns}/{name}/restores` (double-confirmed)
pub async fn trigger_restore(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<TriggerRestoreRequest>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    let target = AuditTarget {
        action: "cluster.restore",
        resource_type: "agistack_restore",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;

    if req.backup_ref.trim().is_empty() {
        return Err(AdminError::BadRequest(
            "backup_ref must be non-empty".into(),
        ));
    }
    if let Some(custom_name) = req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        validate_k8s_name(custom_name, "name")?;
    }
    state
        .operator_port
        .get_cluster(&ns, &name)
        .await?
        .ok_or_else(|| AdminError::NotFound(format!("cluster '{target_ref}' not found")))?;

    let payload = json!({
        "backup_ref": req.backup_ref,
        "restore_s3_artifacts": req.restore_s3_artifacts,
        "suspend_cluster_during_restore": req.suspend_cluster_during_restore,
        "run_post_restore_migration": req.run_post_restore_migration,
    });
    state
        .redeem_confirmation(
            &principal,
            ConfirmRedeemRequest {
                trace_id: &trace_id.0,
                action: "cluster.restore",
                resource_type: "agistack_restore",
                target_ref: &target_ref,
                target_tenant_id: None,
                payload: &payload,
            },
            &req.confirm,
        )
        .await?;

    let receipt = state.operator_port.create_restore(&ns, &name, &req).await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "request_id": receipt.request_id,
                "restore_name": receipt.name,
                "backup_ref": req.backup_ref,
            })),
        )
        .await;

    Ok(Json(receipt))
}

/// `GET /admin/api/v1/cubesandbox-deployments`
pub async fn list_cubesandboxes(
    State(state): State<AppState>,
    Extension(principal): Extension<AdminPrincipal>,
) -> AdminResult<Json<Vec<CubeSandboxDeploymentDto>>> {
    let ns_filter = principal.effective_namespace_filter(state.watch_namespace.as_deref());
    let items = state
        .operator_port
        .list_cubesandboxes(ns_filter.as_deref())
        .await?;
    Ok(Json(items))
}

/// `GET /admin/api/v1/cubesandbox-deployments/{ns}/{name}`
pub async fn get_cubesandbox(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
) -> AdminResult<Json<CubeSandboxDeploymentDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        AuditTarget {
            action: "cubesandbox.get",
            resource_type: "agistack_cubesandbox",
            resource_id: &target_ref,
            target_tenant_id: None,
        },
        PlatformAuditAccessKind::Read,
    )
    .await?;

    let item = state
        .operator_port
        .get_cubesandbox(&ns, &name)
        .await?
        .ok_or_else(|| {
            AdminError::NotFound(format!("AgiStackCubeSandbox '{target_ref}' not found"))
        })?;
    Ok(Json(item))
}

/// `POST /admin/api/v1/cubesandbox-deployments` (strictly enforces Decision D-1 before K8s!)
pub async fn create_cubesandbox(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Json(req): Json<CreateCubeSandboxDeploymentRequest>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    let target_ref = format!("{}/{}", req.namespace, req.name);
    let target = AuditTarget {
        action: "cubesandbox.create",
        resource_type: "agistack_cubesandbox",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &req.namespace,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;

    if let Err(err) = validate_create_cubesandbox(&req) {
        state
            .record_audit(
                &principal,
                &trace_id.0,
                target,
                AuditDetails::denied(
                    PlatformAuditAccessKind::Write,
                    err.message(),
                    json!({ "mode": req.mode, "compute_enabled": req.compute_enabled }),
                ),
            )
            .await;
        return Err(err);
    }

    let receipt = state.operator_port.create_cubesandbox(&req).await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "request_id": receipt.request_id,
                "mode": req.mode,
                "domain": req.domain,
            })),
        )
        .await;

    Ok(Json(receipt))
}

/// `PATCH /admin/api/v1/cubesandbox-deployments/{ns}/{name}` (strictly enforces Decision D-1 before K8s write!)
pub async fn patch_cubesandbox(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Json(req): Json<UpdateCubeSandboxDeploymentRequest>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    let ns = validate_k8s_name(&ns, "namespace")?;
    let name = validate_k8s_name(&name, "name")?;
    let target_ref = format!("{ns}/{name}");
    let target = AuditTarget {
        action: "cubesandbox.update",
        resource_type: "agistack_cubesandbox",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(&state, &principal, &trace_id.0, target).await?;
    require_namespace_scope(
        &state,
        &principal,
        &trace_id.0,
        &ns,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;

    let existing = state
        .operator_port
        .get_cubesandbox(&ns, &name)
        .await?
        .ok_or_else(|| {
            AdminError::NotFound(format!("AgiStackCubeSandbox '{target_ref}' not found"))
        })?;

    let next_compute = req.compute_enabled.unwrap_or(existing.compute_enabled);
    if let Err(err) = validate_cubesandbox_d1(existing.mode, next_compute) {
        state
            .record_audit(
                &principal,
                &trace_id.0,
                target,
                AuditDetails::denied(
                    PlatformAuditAccessKind::Write,
                    err.message(),
                    json!({ "mode": existing.mode, "compute_enabled": next_compute }),
                ),
            )
            .await;
        return Err(err);
    }

    let receipt = state
        .operator_port
        .patch_cubesandbox(&ns, &name, &req)
        .await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            target,
            AuditDetails::allowed_write(json!({
                "request_id": receipt.request_id,
                "api_replicas": req.api_replicas,
                "compute_enabled": next_compute,
            })),
        )
        .await;

    Ok(Json(receipt))
}

/// `DELETE /admin/api/v1/cubesandbox-deployments/{ns}/{name}` (double-confirmed)
pub async fn delete_cubesandbox(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, name)): Path<(String, String)>,
    Json(confirm_body): Json<ConfirmBody>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    delete_cubesandbox_inner(&state, &principal, &trace_id.0, &ns, &name, confirm_body).await
}

/// `DELETE /admin/api/v1/clusters/{ns}/{name}/cubesandbox/{cs_name}` (alias, double-confirmed)
pub async fn delete_cluster_cubesandbox(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((ns, _cluster_name, cs_name)): Path<(String, String, String)>,
    Json(confirm_body): Json<ConfirmBody>,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    delete_cubesandbox_inner(&state, &principal, &trace_id.0, &ns, &cs_name, confirm_body).await
}

async fn delete_cubesandbox_inner(
    state: &AppState,
    principal: &AdminPrincipal,
    trace_id: &str,
    ns: &str,
    cs_name: &str,
    confirm_body: ConfirmBody,
) -> AdminResult<Json<DeclarativeActionReceiptDto>> {
    let ns = validate_k8s_name(ns, "namespace")?;
    let cs_name = validate_k8s_name(cs_name, "name")?;
    let target_ref = format!("{ns}/{cs_name}");
    let target = AuditTarget {
        action: "cubesandbox.delete",
        resource_type: "agistack_cubesandbox",
        resource_id: &target_ref,
        target_tenant_id: None,
    };
    require_operator_or_superadmin(state, principal, trace_id, target).await?;
    require_namespace_scope(
        state,
        principal,
        trace_id,
        &ns,
        target,
        PlatformAuditAccessKind::Write,
    )
    .await?;

    state
        .operator_port
        .get_cubesandbox(&ns, &cs_name)
        .await?
        .ok_or_else(|| {
            AdminError::NotFound(format!("AgiStackCubeSandbox '{target_ref}' not found"))
        })?;

    let submission = confirm_body.into_submission();
    let payload = json!({ "namespace": ns, "name": cs_name });
    state
        .redeem_confirmation(
            principal,
            ConfirmRedeemRequest {
                trace_id,
                action: "cubesandbox.delete",
                resource_type: "agistack_cubesandbox",
                target_ref: &target_ref,
                target_tenant_id: None,
                payload: &payload,
            },
            &submission,
        )
        .await?;

    let receipt = state
        .operator_port
        .delete_cubesandbox(&ns, &cs_name)
        .await?;
    state
        .record_audit(
            principal,
            trace_id,
            target,
            AuditDetails::allowed_write(json!({ "request_id": receipt.request_id })),
        )
        .await;

    Ok(Json(receipt))
}
