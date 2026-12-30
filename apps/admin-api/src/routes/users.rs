//! Identity governance routes: users, memberships, sessions, API keys, and platform role bindings.
//!
//! All write operations in this module are STRICTLY `PlatformSuperadmin` ONLY.

use agistack_admin_contracts::{
    AdminApiKeyDto, AdminMembershipDto, AdminSessionSummaryDto, AdminUserDto,
    CreateAdminUserRequest, UpdateAdminUserRequest, UpdatePlatformRoleRequest,
};
use axum::extract::{Extension, Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{require_superadmin, AdminPrincipal, AuditTarget, RequestTraceId};
use crate::error::{AdminError, AdminResult};
use crate::state::{AppState, AuditDetails};

#[derive(Debug, Deserialize, Default)]
pub struct TenantFilterQuery {
    pub tenant_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct SessionListQuery {
    pub user_id: Option<String>,
    pub tenant_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PutMembershipBody {
    #[serde(default)]
    pub user_id: Option<String>,
    pub role: String,
}

/// `GET /admin/api/v1/users`
pub async fn list_users(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Query(query): Query<TenantFilterQuery>,
) -> AdminResult<Json<Vec<AdminUserDto>>> {
    let users = state
        .auth_store
        .list_users(query.tenant_id.as_deref())
        .await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.users.list",
                resource_type: "user",
                resource_id: query.tenant_id.as_deref().unwrap_or("*"),
                target_tenant_id: query.tenant_id.as_deref(),
            },
            AuditDetails::allowed_read(json!({ "count": users.len() })),
        )
        .await;
    Ok(Json(users))
}

/// `POST /admin/api/v1/users` (PlatformSuperadmin only)
pub async fn create_user(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Json(req): Json<CreateAdminUserRequest>,
) -> AdminResult<Json<AdminUserDto>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.users.create",
            resource_type: "user",
            resource_id: &req.email,
            target_tenant_id: Some(&req.tenant_id),
        },
    )
    .await?;

    let created = state
        .auth_store
        .create_user(
            &req.email,
            &req.display_name,
            &req.password,
            &req.tenant_id,
            &req.role,
        )
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.users.create",
                resource_type: "user",
                resource_id: &created.id,
                target_tenant_id: Some(&req.tenant_id),
            },
            AuditDetails::allowed_write(json!({
                "email": created.email,
                "tenant_id": req.tenant_id,
                "role": req.role,
            })),
        )
        .await;

    Ok(Json(created))
}

/// `PATCH /admin/api/v1/users/{user_id}` (PlatformSuperadmin only; deactivating revokes all sessions)
pub async fn update_user(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(user_id): Path<String>,
    Json(req): Json<UpdateAdminUserRequest>,
) -> AdminResult<Json<AdminUserDto>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.users.update",
            resource_type: "user",
            resource_id: &user_id,
            target_tenant_id: None,
        },
    )
    .await?;

    let active_sessions_before = if req.is_active == Some(false) {
        state
            .auth_store
            .list_user_sessions(&user_id)
            .await?
            .into_iter()
            .filter(|s| s.revoked_at_ms.is_none())
            .count() as u64
    } else {
        0
    };

    let updated = state
        .auth_store
        .update_user(&user_id, req.display_name.as_deref(), req.is_active)
        .await?;

    let mut revoked_sessions = 0_u64;
    let sessions_revoked_atomically = req.is_active == Some(false);
    if sessions_revoked_atomically {
        let extra = state.auth_store.revoke_all_user_sessions(&user_id).await?;
        revoked_sessions = extra.max(active_sessions_before);
    }

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.users.update",
                resource_type: "user",
                resource_id: &user_id,
                target_tenant_id: None,
            },
            AuditDetails::allowed_write(json!({
                "is_active": updated.is_active,
                "revoked_sessions": revoked_sessions,
                "sessions_revoked_atomically": sessions_revoked_atomically,
            })),
        )
        .await;

    Ok(Json(updated))
}

/// `PUT /admin/api/v1/tenants/{tenant_id}/memberships/{user_id}` (PlatformSuperadmin only)
pub async fn assign_membership(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((tenant_id, user_id)): Path<(String, String)>,
    Json(body): Json<PutMembershipBody>,
) -> AdminResult<Json<AdminMembershipDto>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.memberships.assign",
            resource_type: "membership",
            resource_id: &format!("{tenant_id}/{user_id}"),
            target_tenant_id: Some(&tenant_id),
        },
    )
    .await?;

    if let Some(ref body_uid) = body.user_id {
        if body_uid.trim() != user_id {
            return Err(AdminError::BadRequest(
                "body.user_id does not match path user_id".into(),
            ));
        }
    }

    let membership = state
        .auth_store
        .assign_membership(&tenant_id, &user_id, &body.role)
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.memberships.assign",
                resource_type: "membership",
                resource_id: &format!("{tenant_id}/{user_id}"),
                target_tenant_id: Some(&tenant_id),
            },
            AuditDetails::allowed_write(json!({ "role": membership.role })),
        )
        .await;

    Ok(Json(membership))
}

/// `DELETE /admin/api/v1/tenants/{tenant_id}/memberships/{user_id}` (PlatformSuperadmin only)
pub async fn remove_membership(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path((tenant_id, user_id)): Path<(String, String)>,
) -> AdminResult<Json<Value>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.memberships.remove",
            resource_type: "membership",
            resource_id: &format!("{tenant_id}/{user_id}"),
            target_tenant_id: Some(&tenant_id),
        },
    )
    .await?;

    let removed = state
        .auth_store
        .remove_membership(&tenant_id, &user_id)
        .await?;
    if !removed {
        return Err(AdminError::NotFound(format!(
            "membership '{tenant_id}/{user_id}' not found"
        )));
    }

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.memberships.remove",
                resource_type: "membership",
                resource_id: &format!("{tenant_id}/{user_id}"),
                target_tenant_id: Some(&tenant_id),
            },
            AuditDetails::allowed_write(json!({ "removed": true })),
        )
        .await;

    Ok(Json(
        json!({ "removed": true, "tenant_id": tenant_id, "user_id": user_id }),
    ))
}

/// `GET /admin/api/v1/sessions`
pub async fn list_sessions(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Query(query): Query<SessionListQuery>,
) -> AdminResult<Json<Vec<AdminSessionSummaryDto>>> {
    let mut sessions = if let Some(ref uid) = query.user_id {
        state.auth_store.list_user_sessions(uid).await?
    } else {
        let users = state
            .auth_store
            .list_users(query.tenant_id.as_deref())
            .await?;
        let mut all = Vec::new();
        for user in users {
            all.extend(state.auth_store.list_user_sessions(&user.id).await?);
        }
        all
    };
    if let Some(ref tid) = query.tenant_id {
        sessions.retain(|s| s.tenant_id == *tid);
    }
    sessions.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.sessions.list",
                resource_type: "session",
                resource_id: query.user_id.as_deref().unwrap_or("*"),
                target_tenant_id: query.tenant_id.as_deref(),
            },
            AuditDetails::allowed_read(json!({ "count": sessions.len() })),
        )
        .await;

    Ok(Json(sessions))
}

/// `POST /admin/api/v1/sessions/{session_id}/revoke` (PlatformSuperadmin only)
pub async fn revoke_session(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(session_id): Path<String>,
) -> AdminResult<Json<Value>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.sessions.revoke",
            resource_type: "session",
            resource_id: &session_id,
            target_tenant_id: None,
        },
    )
    .await?;

    let revoked = state.auth_store.revoke_session(&session_id).await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.sessions.revoke",
                resource_type: "session",
                resource_id: &session_id,
                target_tenant_id: None,
            },
            AuditDetails::allowed_write(json!({ "revoked": revoked })),
        )
        .await;

    Ok(Json(
        json!({ "revoked": revoked, "session_id": session_id }),
    ))
}

/// `GET /admin/api/v1/api-keys`
pub async fn list_api_keys(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Query(query): Query<TenantFilterQuery>,
) -> AdminResult<Json<Vec<AdminApiKeyDto>>> {
    let keys = if let Some(ref tid) = query.tenant_id {
        state.auth_store.list_api_keys(tid).await?
    } else {
        let tenants = state.auth_store.list_tenants().await?;
        let mut all = Vec::new();
        for t in tenants {
            all.extend(state.auth_store.list_api_keys(&t.id).await?);
        }
        all
    };
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.api_keys.list",
                resource_type: "api_key",
                resource_id: query.tenant_id.as_deref().unwrap_or("*"),
                target_tenant_id: query.tenant_id.as_deref(),
            },
            AuditDetails::allowed_read(json!({ "count": keys.len() })),
        )
        .await;
    Ok(Json(keys))
}

/// `POST /admin/api/v1/api-keys/{key_id}/revoke` (PlatformSuperadmin only)
pub async fn revoke_api_key(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(key_id): Path<String>,
    Query(query): Query<TenantFilterQuery>,
) -> AdminResult<Json<Value>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.api_keys.revoke",
            resource_type: "api_key",
            resource_id: &key_id,
            target_tenant_id: query.tenant_id.as_deref(),
        },
    )
    .await?;

    let resolved_tenant = if let Some(tid) = query.tenant_id {
        tid
    } else {
        let mut found = None;
        for t in state.auth_store.list_tenants().await? {
            let keys = state.auth_store.list_api_keys(&t.id).await?;
            if keys.iter().any(|k| k.id == key_id) {
                found = Some(t.id);
                break;
            }
        }
        found.ok_or_else(|| AdminError::NotFound(format!("api key '{key_id}' not found")))?
    };

    let revoked = state
        .auth_store
        .revoke_api_key(&resolved_tenant, &key_id)
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.api_keys.revoke",
                resource_type: "api_key",
                resource_id: &key_id,
                target_tenant_id: Some(&resolved_tenant),
            },
            AuditDetails::allowed_write(json!({ "revoked": revoked })),
        )
        .await;

    Ok(Json(json!({
        "revoked": revoked,
        "key_id": key_id,
        "tenant_id": resolved_tenant,
    })))
}

/// `PUT /admin/api/v1/platform-roles/{user_id}` (PlatformSuperadmin only)
pub async fn set_platform_role(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(user_id): Path<String>,
    Json(req): Json<UpdatePlatformRoleRequest>,
) -> AdminResult<Json<Value>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.platform_roles.set",
            resource_type: "platform_role",
            resource_id: &user_id,
            target_tenant_id: None,
        },
    )
    .await?;

    let mut allowed_namespaces: Vec<String> = Vec::new();
    for raw_ns in req.allowed_namespaces {
        let trimmed = raw_ns.trim();
        if !trimmed.is_empty()
            && !allowed_namespaces
                .iter()
                .any(|existing| existing == trimmed)
        {
            allowed_namespaces.push(trimmed.to_string());
        }
    }

    let binding = state
        .auth_store
        .set_platform_role(&user_id, req.role, allowed_namespaces, &principal.user_id)
        .await?;

    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.platform_roles.set",
                resource_type: "platform_role",
                resource_id: &user_id,
                target_tenant_id: None,
            },
            AuditDetails::allowed_write(json!({
                "role": binding.role.as_str(),
                "allowed_namespaces": binding.allowed_namespaces,
            })),
        )
        .await;

    Ok(Json(json!({
        "user_id": binding.user_id,
        "role": binding.role,
        "allowed_namespaces": binding.allowed_namespaces,
        "granted_by": binding.granted_by,
        "granted_at_ms": binding.granted_at_ms,
    })))
}

/// `DELETE /admin/api/v1/platform-roles/{user_id}` (PlatformSuperadmin only)
pub async fn revoke_platform_role(
    State(state): State<AppState>,
    Extension(trace_id): Extension<RequestTraceId>,
    Extension(principal): Extension<AdminPrincipal>,
    Path(user_id): Path<String>,
) -> AdminResult<Json<Value>> {
    require_superadmin(
        &state,
        &principal,
        &trace_id.0,
        AuditTarget {
            action: "admin.platform_roles.revoke",
            resource_type: "platform_role",
            resource_id: &user_id,
            target_tenant_id: None,
        },
    )
    .await?;

    let revoked = state.auth_store.revoke_platform_role(&user_id).await?;
    state
        .record_audit(
            &principal,
            &trace_id.0,
            AuditTarget {
                action: "admin.platform_roles.revoke",
                resource_type: "platform_role",
                resource_id: &user_id,
                target_tenant_id: None,
            },
            AuditDetails::allowed_write(json!({ "revoked": revoked })),
        )
        .await;

    Ok(Json(json!({ "revoked": revoked, "user_id": user_id })))
}
