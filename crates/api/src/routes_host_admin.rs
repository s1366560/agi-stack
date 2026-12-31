//! Pure Host Admin routes covering the 5 Host responsibilities:
//! - Auth, Tenants, Users, Memberships, API Keys (`/auth/*`, `/tenants/*`, `/users/*`)
//! - Open RBAC Permissions Catalog & Security Audit (`/permissions/*`)
//! - Event Bus Management (`/events/*`)
//! - Dynamic Route Inspection (`/routes`)
//! - Live UI Assembly (`/ui/assembly`)

use agistack_runtime::{
    EventEnvelope, PrincipalContext, HOST_PERM_EVENTS_INSPECT, HOST_PERM_EVENTS_PUBLISH,
    HOST_PERM_PERMISSIONS_MANAGE, HOST_PERM_PLUGINS_INSPECT, HOST_PERM_PLUGINS_MANAGE,
    HOST_PERM_ROUTES_INSPECT, HOST_PERM_TENANTS_ADMIN, HOST_PERM_USERS_MANAGE,
};
use agistack_vault_auth::TenantRole;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::contracts_host::{
    AssignMembershipRequest, CreateTenantRequest, CreateUserRequest, EventAuditDto,
    EventCatalogDto, MembershipDto, PermissionCatalogDto, PublishEventRequest, RegisteredRouteDto,
    SecurityAuditDto, TenantDto, UiAssemblyDto, UiHostAccessDto, UserDto,
};
use crate::platform_audit::{
    outcome_and_reason_for_error, AuditWriteSpec, AuditedPrincipal, HostAuditOutcome,
};
use crate::routes_host_auth::host_auth_routes;
use crate::state::ApiState;

#[path = "routes_host_network_policy.rs"]
mod network_policy_routes;

pub fn host_admin_routes() -> Router<ApiState> {
    Router::new()
        .merge(host_auth_routes())
        .route("/tenants", get(list_tenants).post(create_tenant))
        .route(
            "/tenants/{id}/preferences",
            axum::routing::patch(crate::routes_host_preferences::update_tenant_preferences),
        )
        .route(
            "/tenants/{id}/members",
            get(list_memberships).post(assign_membership),
        )
        .route("/users", get(list_users).post(create_user))
        .route("/permissions/catalog", get(list_permissions_catalog))
        .route("/permissions/audit", get(list_security_audit))
        .route(
            "/security/network-policy",
            get(network_policy_routes::get_global_network_policy)
                .put(network_policy_routes::update_global_network_policy),
        )
        .route(
            "/security/network-policy/test",
            post(network_policy_routes::test_global_network_policy),
        )
        .route("/events/catalog", get(list_event_catalog))
        .route("/events/log", get(list_event_log))
        .route("/events/publish", post(publish_admin_event))
        .route("/routes", get(list_registered_routes))
        .route("/ui/assembly", get(get_ui_assembly))
        .route(
            "/ui/plugins/{id}/events",
            post(crate::plugin_events::publish),
        )
        .route("/ui/client-slots/reply", post(reply_client_slots))
}

fn has_perm(state: &ApiState, principal: &PrincipalContext, perm: &str) -> bool {
    state
        .kernel
        .permissions()
        .check_principal_permission(principal, perm)
        .is_ok()
}

pub(crate) fn require_perm(
    state: &ApiState,
    principal: &PrincipalContext,
    perm: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    state
        .kernel
        .permissions()
        .check_principal_permission(principal, perm)
        .map_err(|detail| {
            state.metrics.record_auth_failure(
                crate::metrics::AuthMethodLabel::from_auth_method(&principal.auth_method),
                crate::metrics::AuthFailureReason::Forbidden,
            );
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "forbidden", "permission": perm, "detail": detail })),
            )
        })
}

pub(crate) fn bad_req(msg: String) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg })))
}

pub(crate) fn ensure_tenant_access(
    principal: &PrincipalContext,
    target_tenant_id: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    if principal.is_platform_superadmin() || principal.tenant_id == target_tenant_id {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "forbidden",
                "detail": format!(
                    "cross-tenant access denied (caller tenant '{}', target tenant '{}')",
                    principal.tenant_id, target_tenant_id
                )
            })),
        ))
    }
}

pub(crate) fn ensure_role_assignable(
    principal: &PrincipalContext,
    target_role: TenantRole,
) -> Result<(), (StatusCode, Json<Value>)> {
    if target_role == TenantRole::Superadmin && !principal.is_platform_superadmin() {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "forbidden",
                "detail": "only platform superadmins may grant superadmin role"
            })),
        ));
    }
    if target_role == TenantRole::Owner
        && !principal.is_platform_superadmin()
        && principal.role != "owner"
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "forbidden",
                "detail": "only tenant owners or platform superadmins may grant owner role"
            })),
        ));
    }
    Ok(())
}

async fn list_tenants(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Vec<TenantDto>>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_TENANTS_ADMIN)?;
    let items = state.identity.list_tenants().map_err(bad_req)?;
    let scoped = if principal.is_platform_superadmin() {
        items
    } else {
        items
            .into_iter()
            .filter(|t| t.id == principal.tenant_id)
            .collect()
    };
    Ok(Json(scoped.into_iter().map(Into::into).collect()))
}

async fn create_tenant(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Json(req): Json<CreateTenantRequest>,
) -> Result<Json<TenantDto>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let res = (|| {
        require_perm(&state, principal, HOST_PERM_TENANTS_ADMIN)?;
        if !principal.is_platform_superadmin() {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": "creating new tenants requires platform superadmin privilege"
                })),
            ));
        }
        let record = state
            .identity
            .ensure_tenant(&req.id, &req.name)
            .map_err(bad_req)?;
        Ok(Json(record.into()))
    })();
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: Some(&req.id),
            action: "admin.tenant.create",
            resource_type: "tenant",
            resource_id: &req.id,
            summary: json!({ "tenant_id": req.id, "name": req.name }),
        },
        res,
    )
    .await
}

async fn list_users(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Vec<UserDto>>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_USERS_MANAGE)?;
    let items = if principal.is_platform_superadmin() {
        state.identity.list_users().map_err(bad_req)?
    } else {
        state
            .identity
            .list_users_for_tenant(&principal.tenant_id)
            .map_err(bad_req)?
    };
    Ok(Json(items.into_iter().map(Into::into).collect()))
}

async fn create_user(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Json(req): Json<CreateUserRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let res = async {
        require_perm(&state, principal, HOST_PERM_USERS_MANAGE)?;
        ensure_tenant_access(principal, &req.tenant_id)?;
        let role = TenantRole::parse(&req.role)
            .ok_or_else(|| bad_req(format!("invalid role '{}'", req.role)))?;
        ensure_role_assignable(principal, role)?;
        let quota_res_id = if let Some(ref guard) = state.governance_guard {
            let idem = format!("member:{}:{}", req.tenant_id, uuid::Uuid::new_v4().simple());
            guard
                .reserve_api_quota(
                    &req.tenant_id,
                    crate::governance::ApiQuotaDimension::Members,
                    1,
                    &format!("member:{}", req.email.trim()),
                    &idem,
                )
                .await
                .map_err(|denial| {
                    crate::governance::record_api_quota_denial(
                        &state,
                        crate::governance::ApiQuotaDimension::Members,
                        &denial,
                    );
                    crate::governance::denial_to_json_err(denial)
                })?
        } else {
            None
        };
        let created = state.identity.create_user(
            &req.email,
            &req.display_name,
            &req.password,
            &req.tenant_id,
            role,
        );
        match created {
            Ok((user, membership)) => {
                if let (Some(guard), Some(res_id)) = (&state.governance_guard, quota_res_id) {
                    let _ = guard.commit_api_quota(&res_id).await;
                }
                Ok((UserDto::from(user), MembershipDto::from(membership)))
            }
            Err(err) => {
                if let (Some(guard), Some(res_id)) = (&state.governance_guard, quota_res_id) {
                    guard.release_api_quota(&res_id).await;
                }
                Err(bad_req(err))
            }
        }
    }
    .await;
    let summary = json!({
        "email": req.email.trim(),
        "display_name": req.display_name,
        "tenant_id": req.tenant_id,
        "role": req.role,
    });
    match res {
        Ok((user, membership)) => {
            ctx.record_write(
                &state,
                AuditWriteSpec {
                    target_tenant_id: Some(&req.tenant_id),
                    action: "admin.user.create",
                    resource_type: "user",
                    resource_id: &user.id,
                    summary,
                },
                HostAuditOutcome::Allowed,
                None,
            )
            .await;
            Ok(Json(json!({ "user": user, "membership": membership })))
        }
        Err((status, body)) => {
            let (outcome, reason) = outcome_and_reason_for_error(status, &body.0);
            ctx.record_write(
                &state,
                AuditWriteSpec {
                    target_tenant_id: Some(&req.tenant_id),
                    action: "admin.user.create",
                    resource_type: "user",
                    resource_id: req.email.trim(),
                    summary,
                },
                outcome,
                reason,
            )
            .await;
            Err((status, body))
        }
    }
}

async fn list_memberships(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Path(tenant_id): Path<String>,
) -> Result<Json<Vec<MembershipDto>>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_TENANTS_ADMIN)?;
    ensure_tenant_access(&principal, &tenant_id)?;
    let items = state
        .identity
        .list_memberships(&tenant_id)
        .map_err(bad_req)?;
    Ok(Json(items.into_iter().map(Into::into).collect()))
}

async fn assign_membership(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Path(tenant_id): Path<String>,
    Json(req): Json<AssignMembershipRequest>,
) -> Result<Json<MembershipDto>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let res = async {
        require_perm(&state, principal, HOST_PERM_TENANTS_ADMIN)?;
        ensure_tenant_access(principal, &tenant_id)?;
        let role = TenantRole::parse(&req.role)
            .ok_or_else(|| bad_req(format!("invalid role '{}'", req.role)))?;
        ensure_role_assignable(principal, role)?;
        let existing_role = state
            .identity
            .get_membership_role(&tenant_id, &req.user_id)
            .map_err(bad_req)?;
        if !principal.is_platform_superadmin() {
            let Some(existing_role) = existing_role else {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "forbidden",
                        "detail": "only platform superadmins may attach external users to a tenant"
                    })),
                ));
            };
            let is_target_superadmin = state
                .identity
                .user_has_superadmin_role(&req.user_id)
                .map_err(bad_req)?;
            if is_target_superadmin {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "forbidden",
                        "detail": "only platform superadmins may modify a superadmin user's membership"
                    })),
                ));
            }
            ensure_role_assignable(principal, existing_role)?;
        }
        let quota_res_id = if existing_role.is_none() {
            if let Some(ref guard) = state.governance_guard {
                let idem = format!(
                    "membership:{}:{}:{}",
                    tenant_id,
                    req.user_id,
                    uuid::Uuid::new_v4().simple()
                );
                guard
                    .reserve_api_quota(
                        &tenant_id,
                        crate::governance::ApiQuotaDimension::Members,
                        1,
                        &format!("member:{}", req.user_id),
                        &idem,
                    )
                    .await
                    .map_err(|denial| {
                        crate::governance::record_api_quota_denial(
                            &state,
                            crate::governance::ApiQuotaDimension::Members,
                            &denial,
                        );
                        crate::governance::denial_to_json_err(denial)
                    })?
            } else {
                None
            }
        } else {
            None
        };
        match state
            .identity
            .assign_membership(&tenant_id, &req.user_id, role)
        {
            Ok(rec) => {
                if let (Some(guard), Some(res_id)) = (&state.governance_guard, quota_res_id) {
                    let _ = guard.commit_api_quota(&res_id).await;
                }
                Ok(Json(rec.into()))
            }
            Err(err) => {
                if let (Some(guard), Some(res_id)) = (&state.governance_guard, quota_res_id) {
                    guard.release_api_quota(&res_id).await;
                }
                Err(bad_req(err))
            }
        }
    }
    .await;
    let rid = format!("{tenant_id}:{}", req.user_id);
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: Some(&tenant_id),
            action: "admin.membership.assign",
            resource_type: "membership",
            resource_id: &rid,
            summary: json!({ "user_id": req.user_id, "role": req.role }),
        },
        res,
    )
    .await
}

async fn list_permissions_catalog(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Vec<PermissionCatalogDto>>, (StatusCode, Json<Value>)> {
    let allowed = has_perm(&state, &principal, HOST_PERM_PERMISSIONS_MANAGE)
        || has_perm(&state, &principal, HOST_PERM_PLUGINS_INSPECT)
        || has_perm(&state, &principal, HOST_PERM_TENANTS_ADMIN)
        || has_perm(&state, &principal, HOST_PERM_USERS_MANAGE);
    if !allowed {
        state.metrics.record_auth_failure(
            crate::metrics::AuthMethodLabel::from_auth_method(&principal.auth_method),
            crate::metrics::AuthFailureReason::Forbidden,
        );
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "forbidden",
                "permission": HOST_PERM_PERMISSIONS_MANAGE,
                "detail": "inspecting the permissions catalog requires tenant administrator or platform superadmin privilege"
            })),
        ));
    }
    let items = state
        .kernel
        .permissions()
        .catalog()
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(Json(items))
}

#[derive(Deserialize)]
struct LimitQuery {
    #[serde(default)]
    limit: Option<usize>,
}

async fn list_security_audit(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Query(q): Query<LimitQuery>,
) -> Result<Json<Vec<SecurityAuditDto>>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_EVENTS_INSPECT)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 512);
    let items = if principal.is_platform_superadmin() {
        state.kernel.permissions().audit_log(limit)
    } else {
        let filtered: Vec<_> = state
            .kernel
            .permissions()
            .audit_log(512)
            .into_iter()
            .filter(|r| r.tenant_id == principal.tenant_id)
            .collect();
        let skip = filtered.len().saturating_sub(limit);
        filtered.into_iter().skip(skip).collect()
    };
    Ok(Json(items.into_iter().map(Into::into).collect()))
}

async fn list_event_catalog(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Vec<EventCatalogDto>>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_EVENTS_INSPECT)?;
    let items = state
        .kernel
        .events()
        .catalog()
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(Json(items))
}

async fn list_event_log(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Query(q): Query<LimitQuery>,
) -> Result<Json<Vec<EventAuditDto>>, (StatusCode, Json<Value>)> {
    require_perm(&state, &principal, HOST_PERM_EVENTS_INSPECT)?;
    let limit = q.limit.unwrap_or(100).clamp(1, 512);
    let tenant_filter = if principal.is_platform_superadmin() {
        None
    } else {
        Some(principal.tenant_id.as_str())
    };
    let items = state
        .kernel
        .events()
        .recent_events(tenant_filter, limit)
        .into_iter()
        .map(Into::into)
        .collect();
    Ok(Json(items))
}

async fn publish_admin_event(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Json(req): Json<PublishEventRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let principal = &ctx.principal;
    let topic_owned = req.topic.trim().to_string();
    let payload_keys: Vec<String> = req
        .payload
        .as_object()
        .map(|m| m.keys().take(64).cloned().collect())
        .unwrap_or_default();
    let payload_bytes = serde_json::to_vec(&req.payload)
        .map(|b| b.len())
        .unwrap_or(0);
    let summary = json!({
        "topic": topic_owned,
        "payload_keys": payload_keys,
        "payload_bytes": payload_bytes,
    });
    let res = async {
        if !principal.is_platform_superadmin() {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "detail": "publishing host events requires platform superadmin privilege"
                })),
            ));
        }
        require_perm(&state, principal, HOST_PERM_EVENTS_PUBLISH)?;
        if topic_owned.is_empty() {
            return Err(bad_req("topic must not be empty".into()));
        }
        let delivered = state
            .kernel
            .events()
            .publish(EventEnvelope::new(
                topic_owned.clone(),
                "host.admin",
                principal,
                req.payload,
            ))
            .await;
        Ok(Json(
            json!({ "topic": topic_owned, "delivered": delivered }),
        ))
    }
    .await;
    ctx.audit_write(
        &state,
        AuditWriteSpec {
            target_tenant_id: None,
            action: "admin.event.publish",
            resource_type: "event",
            resource_id: &topic_owned,
            summary,
        },
        res,
    )
    .await
}

async fn list_registered_routes(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Vec<RegisteredRouteDto>>, (StatusCode, Json<Value>)> {
    use agistack_runtime::ScopedWsPort;
    require_perm(&state, &principal, HOST_PERM_ROUTES_INSPECT)?;
    let items = state
        .kernel
        .routes()
        .list()
        .into_iter()
        .chain(state.kernel.ws_routes().list_ws())
        .map(Into::into)
        .collect();
    Ok(Json(items))
}

async fn get_ui_assembly(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> impl axum::response::IntoResponse {
    let allowed = |permission| require_perm(&state, &principal, permission).is_ok();
    let plugin_admin = |permission| {
        crate::routes_plugins::require_plugin_admin(&state, &principal, permission).is_ok()
    };
    let actions = UiHostAccessDto {
        can_inspect_plugins: plugin_admin(HOST_PERM_PLUGINS_INSPECT),
        can_manage_plugins: plugin_admin(HOST_PERM_PLUGINS_MANAGE),
        can_manage_grants: plugin_admin(HOST_PERM_PERMISSIONS_MANAGE),
        can_admin_tenants: allowed(HOST_PERM_TENANTS_ADMIN),
        can_create_tenants: principal.is_platform_superadmin() && allowed(HOST_PERM_TENANTS_ADMIN),
        can_manage_users: allowed(HOST_PERM_USERS_MANAGE),
        can_inspect_events: allowed(HOST_PERM_EVENTS_INSPECT),
        can_publish_events: principal.is_platform_superadmin() && allowed(HOST_PERM_EVENTS_PUBLISH),
        can_inspect_routes: allowed(HOST_PERM_ROUTES_INSPECT),
        can_manage_network_policy: network_policy_routes::can_manage_network_policy(
            &state, &principal,
        ),
    };
    let mut dto = UiAssemblyDto::from(state.plugin_manager.ui_assembly().await);
    dto.session_plugins = Some(
        dto.active_plugins
            .iter()
            .filter(|id| state.plugin_manager.session_ui(id))
            .cloned()
            .collect(),
    );
    dto.parallel_plugins = Some(
        dto.active_plugins
            .iter()
            .filter(|id| state.plugin_manager.allows_parallel_ui(id))
            .cloned()
            .collect(),
    );
    if !actions.can_inspect_plugins {
        // Custom panels can still use their own authorized read routes.
        dto.settings_sections.retain_mut(|section| {
            section.revision = None;
            section.patch_fields = None;
            section.schema = None;
            section.ui_schema = json!({});
            section.value = json!({});
            section.secret_fields.clear();
            section.settings_view.is_some()
        });
    }
    dto.plugin_generations = Some(
        dto.active_plugins
            .iter()
            .filter_map(|id| {
                crate::plugin_events::generation(&state, id).map(|version| (id.clone(), version))
            })
            .collect(),
    );
    dto.host_access = Some(actions);
    (
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(dto),
    )
}

async fn reply_client_slots(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Json(req): Json<crate::contracts_dynamic::ClientSlotsReplyRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    if state
        .plugin_manager
        .profile_name()
        .eq_ignore_ascii_case("cloud")
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "forbidden",
                "detail": "client_slots inspection is disabled on the cloud profile"
            })),
        ));
    }
    require_perm(&state, &principal, HOST_PERM_EVENTS_INSPECT)?;
    let request_id = req.request_id.trim().to_string();
    if request_id.is_empty() {
        return Err(bad_req("request_id must not be empty".to_string()));
    }
    let snapshot: agistack_plugins::client_slots::ClientSlotsSnapshot = req.into();
    state
        .plugin_manager
        .submit_client_slots_reply(&request_id, &principal.tenant_id, snapshot)
        .map_err(|detail| {
            let status = if detail.contains("denied") {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(json!({ "error": detail })))
        })?;
    Ok(Json(json!({ "accepted": true, "request_id": request_id })))
}
