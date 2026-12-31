//! Panel references are authenticated management calls. Only their immutable
//! module and combo GET routes accept restricted browser cookies.
use agistack_plugins::ui::{UiLeaseError, UiLeaseSnapshot};
use agistack_runtime::PrincipalContext;
use axum::extract::{Extension, OriginalUri, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::json;

use crate::client_assets::{combo_response, module_response};
use crate::client_tickets::{self, lease_owner, AssetAccess};
use crate::contracts_host::{
    ClientBootGraphDto, ClientBootPluginDto, UiAssemblyDto, UiLeaseBatchRenewItemDto,
    UiLeaseBatchRenewRequestDto, UiLeaseBatchRenewResponseDto, UiLeaseBlockingSummaryDto,
    UiLeaseDto, UiLeaseReclaimReportDto, UiLeaseReclaimRequestDto, UiLeaseRequestDto,
};
use crate::state::ApiState;

const MAX_BATCH_RENEW: usize = 64;

pub(crate) fn routes() -> Router<ApiState> {
    Router::new()
        .route("/ui/leases", get(list).post(acquire))
        .route("/ui/leases/blocking", get(blocking_leases))
        .route("/ui/leases/reclaim", post(reclaim))
        .route("/ui/leases/renew-batch", post(renew_batch))
        .route("/ui/leases/{lease}/renew", post(renew))
        .route("/ui/leases/{lease}", delete(release))
        .route("/ui/leases/logout", post(logout))
}

pub(crate) fn resource_routes() -> Router<ApiState> {
    Router::new()
        .route(
            "/api/v1/plugins/{id}/leases/{lease}/modules/{rev}/{*path}",
            get(module),
        )
        .route("/api/v1/plugins/leases/{lease}/combo.mjs", get(combo))
        .route("/api/v1/plugins/leases/{lease}/combo.mjs.map", get(combo))
}

fn status(err: UiLeaseError) -> StatusCode {
    match err {
        UiLeaseError::Missing => StatusCode::NOT_FOUND,
        UiLeaseError::Invalid => StatusCode::BAD_REQUEST,
        UiLeaseError::Conflict => StatusCode::CONFLICT,
        UiLeaseError::Capacity => StatusCode::TOO_MANY_REQUESTS,
        UiLeaseError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

pub(crate) fn module_url(id: &str, key: &str, rev: &str, entry: &str) -> String {
    format!("/api/v1/plugins/{id}/leases/{key}/modules/{rev}/{entry}")
}

fn project(snapshot: UiLeaseSnapshot) -> UiLeaseDto {
    let key = snapshot.lease_id;
    let mut assembly = UiAssemblyDto::from(snapshot.assembly);
    assembly.parallel_plugins = Some(vec![snapshot.plugin_id.clone()]);
    assembly.plugin_generations = Some(
        snapshot
            .modules
            .iter()
            .map(|(id, _)| (id.clone(), snapshot.generation.clone()))
            .collect(),
    );
    let mut configs = snapshot.configs;
    let plugins = snapshot
        .modules
        .into_iter()
        .map(|(id, row)| {
            let entries = row
                .entries
                .iter()
                .map(|entry| module_url(&id, &key, &row.revision, entry))
                .collect();
            let config = configs.remove(&id).unwrap_or_else(|| json!({}));
            ClientBootPluginDto {
                sandbox: row.sandbox.then_some(true),
                version: Some(row.version),
                plugin_id: id,
                rev: row.revision,
                entries,
                external_imports: row.imports,
                config,
            }
        })
        .collect();
    UiLeaseDto {
        lease_id: key,
        plugin_id: snapshot.plugin_id,
        scope: snapshot.scope,
        entry: snapshot.entry,
        generation: snapshot.generation,
        expires_at_ms: snapshot.expires_at_ms,
        graph: ClientBootGraphDto { plugins },
        assembly,
    }
}

fn response(
    state: &ApiState,
    principal: &PrincipalContext,
    headers: &HeaderMap,
    rows: Vec<UiLeaseDto>,
    list: bool,
) -> Result<Response, StatusCode> {
    let has_rows = !rows.is_empty();
    let mut result = if list {
        Json(&rows).into_response()
    } else {
        Json(rows.first().ok_or(StatusCode::NOT_FOUND)?).into_response()
    };
    result
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if principal.auth_method == "jwt" && has_rows {
        let cookie = client_tickets::issue_lease_session(state, headers)?;
        result.headers_mut().append(header::SET_COOKIE, cookie);
    }
    Ok(result)
}

async fn list(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let owner = lease_owner(&state, &principal, &headers)?;
    let _issuing = state.asset_tickets.leases.read().await;
    let rows = state
        .plugin_manager
        .list_ui_leases(&owner)
        .await
        .map_err(status)?;
    response(
        &state,
        &principal,
        &headers,
        rows.into_iter().map(project).collect(),
        true,
    )
}

pub(crate) async fn acquire_ui_lease_guarded(
    state: &ApiState,
    guard: &dyn crate::governance::TenantGovernanceGuard,
    owner: &agistack_plugins::ui::UiLeaseOwner,
    principal: &PrincipalContext,
    req: &UiLeaseRequestDto,
    existing_lease_id: Option<String>,
) -> Result<UiLeaseSnapshot, Response> {
    if let Some(found_id) = existing_lease_id {
        match state
            .plugin_manager
            .acquire_ui_lease(
                owner,
                principal,
                agistack_plugins::ui::UiLeaseRequest {
                    plugin_id: &req.plugin_id,
                    scope: &req.scope,
                    entry: &req.entry,
                    expected_lease_id: Some(found_id.as_str()),
                    session_id: req.session_id.as_deref(),
                },
            )
            .await
        {
            Ok(row) => return Ok(row),
            // Lease vanished or rotated between lookup and acquire; fall through to
            // authoritative UiLeases quota admission so a new lease can never bypass cap.
            Err(UiLeaseError::Missing) => {}
            Err(err) => return Err(status(err).into_response()),
        }
    }

    let idem = format!(
        "ui_lease:{}:{}",
        principal.tenant_id,
        uuid::Uuid::new_v4().simple()
    );
    let quota_res_id = guard
        .reserve_api_quota(
            &principal.tenant_id,
            crate::governance::ApiQuotaDimension::UiLeases,
            1,
            &format!("ui_lease:{}:{}", req.plugin_id, req.scope),
            &idem,
        )
        .await
        .map_err(|denial| {
            crate::governance::record_api_quota_denial(
                state,
                crate::governance::ApiQuotaDimension::UiLeases,
                &denial,
            );
            crate::governance::denial_to_response(denial)
        })?;

    match state
        .plugin_manager
        .acquire_ui_lease(
            owner,
            principal,
            agistack_plugins::ui::UiLeaseRequest {
                plugin_id: &req.plugin_id,
                scope: &req.scope,
                entry: &req.entry,
                expected_lease_id: None,
                session_id: req.session_id.as_deref(),
            },
        )
        .await
    {
        Ok(row) => {
            if let Some(res_id) = quota_res_id {
                let _ = guard.commit_api_quota(&res_id).await;
            }
            Ok(row)
        }
        Err(err) => {
            if let Some(res_id) = quota_res_id {
                guard.release_api_quota(&res_id).await;
            }
            Err(status(err).into_response())
        }
    }
}

async fn acquire(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
    Json(req): Json<UiLeaseRequestDto>,
) -> Result<Response, Response> {
    let owner = lease_owner(&state, &principal, &headers).map_err(IntoResponse::into_response)?;
    let _issuing = state.asset_tickets.leases.read().await;
    let row = match (&state.governance_guard, req.expected_lease_id.as_deref()) {
        (Some(guard), None) => {
            let existing_lease_id = state
                .plugin_manager
                .find_ui_lease_id_for_scope(&owner, &req.plugin_id, &req.scope)
                .await;
            acquire_ui_lease_guarded(
                &state,
                guard.as_ref(),
                &owner,
                &principal,
                &req,
                existing_lease_id,
            )
            .await?
        }
        _ => state
            .plugin_manager
            .acquire_ui_lease(
                &owner,
                &principal,
                agistack_plugins::ui::UiLeaseRequest {
                    plugin_id: &req.plugin_id,
                    scope: &req.scope,
                    entry: &req.entry,
                    expected_lease_id: req.expected_lease_id.as_deref(),
                    session_id: req.session_id.as_deref(),
                },
            )
            .await
            .map_err(|err| status(err).into_response())?,
    };
    response(&state, &principal, &headers, vec![project(row)], false)
        .map_err(IntoResponse::into_response)
}

async fn renew(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Result<Response, StatusCode> {
    let owner = lease_owner(&state, &principal, &headers)?;
    let _issuing = state.asset_tickets.leases.read().await;
    let row = state
        .plugin_manager
        .ui_lease(&owner, &key, Some(&principal))
        .await
        .map_err(status)?;
    response(&state, &principal, &headers, vec![project(row)], false)
}

async fn renew_batch(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
    Json(req): Json<UiLeaseBatchRenewRequestDto>,
) -> Result<Response, StatusCode> {
    if req.lease_ids.is_empty() || req.lease_ids.len() > MAX_BATCH_RENEW {
        return Err(StatusCode::BAD_REQUEST);
    }
    let owner = lease_owner(&state, &principal, &headers)?;
    let _issuing = state.asset_tickets.leases.read().await;
    let mut seen = std::collections::HashSet::with_capacity(req.lease_ids.len());
    let mut keys = Vec::with_capacity(req.lease_ids.len());
    for raw_id in req.lease_ids {
        let key = raw_id.trim().to_string();
        if !key.is_empty() && seen.insert(key.clone()) {
            keys.push(key);
        }
    }
    if keys.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let outcomes = state
        .plugin_manager
        .renew_ui_leases_batch(&owner, &keys, &principal)
        .await
        .map_err(status)?;
    let mut any_ok = false;
    let mut results = Vec::with_capacity(outcomes.len());
    for (key, outcome) in outcomes {
        match outcome {
            Ok(snapshot) => {
                any_ok = true;
                results.push(UiLeaseBatchRenewItemDto {
                    lease_id: key,
                    status: StatusCode::OK.as_u16(),
                    lease: Some(project(snapshot)),
                    error: None,
                });
            }
            Err(err) => {
                let code = status(err);
                results.push(UiLeaseBatchRenewItemDto {
                    lease_id: key,
                    status: code.as_u16(),
                    lease: None,
                    error: Some(
                        code.canonical_reason()
                            .unwrap_or("lease unavailable")
                            .to_string(),
                    ),
                });
            }
        }
    }
    let mut resp = Json(UiLeaseBatchRenewResponseDto { results }).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if principal.auth_method == "jwt" && any_ok {
        let cookie = client_tickets::issue_lease_session(&state, &headers)?;
        resp.headers_mut().append(header::SET_COOKIE, cookie);
    }
    Ok(resp)
}

async fn release(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> Result<Response, StatusCode> {
    close(&state, &principal, &headers, Some(&key)).await
}

async fn logout(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    close(&state, &principal, &headers, None).await
}

async fn close(
    state: &ApiState,
    principal: &PrincipalContext,
    headers: &HeaderMap,
    key: Option<&str>,
) -> Result<Response, StatusCode> {
    let owner = lease_owner(state, principal, headers)?;
    let _closing = state.asset_tickets.leases.write().await;
    let result = state.plugin_manager.release_ui_leases(&owner, key).await;
    let mut response = StatusCode::NO_CONTENT.into_response();
    // Logout must revoke credentials even if persistent cleanup failed.
    // Never echo an unverified path parameter into a cookie name.
    if principal.auth_method == "jwt" && (key.is_none() || result.is_ok()) {
        let revoke_session = key.is_none() || matches!(result, Ok(0));
        for cookie in client_tickets::revoke_lease(state, headers, key, revoke_session)? {
            response.headers_mut().append(header::SET_COOKIE, cookie);
        }
    }
    if key.is_none() {
        response.headers_mut().insert(
            axum::http::header::HeaderName::from_static("clear-site-data"),
            HeaderValue::from_static("\"cache\""),
        );
    }
    result.map_err(status)?;
    Ok(response)
}

#[derive(Default, serde::Deserialize)]
struct BlockingLeasesQuery {
    #[serde(default)]
    plugin_id: Option<String>,
}

async fn blocking_leases(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    Query(query): Query<BlockingLeasesQuery>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    crate::routes_plugins::require_plugin_admin(
        &state,
        &principal,
        agistack_runtime::HOST_PERM_PLUGINS_INSPECT,
    )?;
    let summaries: Vec<UiLeaseBlockingSummaryDto> = state
        .plugin_manager
        .blocking_ui_leases(query.plugin_id.as_deref())
        .await
        .map_err(|err| {
            (
                status(err),
                Json(json!({ "error": "failed to inspect blocking UI leases" })),
            )
        })?
        .into_iter()
        .map(Into::into)
        .collect();
    let mut resp = Json(summaries).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn reclaim(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
    body: Option<Json<UiLeaseReclaimRequestDto>>,
) -> Result<Json<UiLeaseReclaimReportDto>, (StatusCode, Json<serde_json::Value>)> {
    crate::routes_plugins::require_plugin_admin(
        &state,
        &principal,
        agistack_runtime::HOST_PERM_PLUGINS_MANAGE,
    )?;
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let _closing = state.asset_tickets.leases.write().await;
    let report = state
        .plugin_manager
        .reclaim_ui_leases(req.plugin_id.as_deref(), req.idle_ms)
        .await
        .map_err(|err| {
            (
                status(err),
                Json(json!({ "error": "failed to reclaim UI leases" })),
            )
        })?;
    Ok(Json(report.into()))
}

async fn module(
    State(state): State<ApiState>,
    Path((id, key, rev, path)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let (access, owner) = AssetAccess::leased(&state, &headers, &key).await?;
    if !access.permits(&id, &rev) {
        return Err(StatusCode::NOT_FOUND.into_response());
    }
    let mut asset = state
        .plugin_manager
        .ui_lease_asset(&owner, &key, &id, &rev, &path)
        .await;
    if asset.is_none() && state.plugin_manager.is_cluster_mode() {
        match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
            agistack_plugins::CatchUpOutcome::Converged => {
                asset = state
                    .plugin_manager
                    .ui_lease_asset(&owner, &key, &id, &rev, &path)
                    .await;
            }
            agistack_plugins::CatchUpOutcome::TimedOut
            | agistack_plugins::CatchUpOutcome::Degraded => {
                return Err(crate::plugin_sync_catchup::plugin_syncing_503_response());
            }
            agistack_plugins::CatchUpOutcome::AlreadyCurrent => {}
        }
    }
    let (mime, data) = asset.ok_or_else(|| StatusCode::NOT_FOUND.into_response())?;
    Ok(module_response(&headers, mime, data))
}

async fn combo(
    State(state): State<ApiState>,
    Path(key): Path<String>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let (access, owner) = AssetAccess::leased(&state, &headers, &key).await?;
    let mut row_res = state.plugin_manager.ui_lease(&owner, &key, None).await;
    if matches!(row_res, Err(UiLeaseError::Missing)) && state.plugin_manager.is_cluster_mode() {
        match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
            agistack_plugins::CatchUpOutcome::Converged => {
                row_res = state.plugin_manager.ui_lease(&owner, &key, None).await;
            }
            agistack_plugins::CatchUpOutcome::TimedOut
            | agistack_plugins::CatchUpOutcome::Degraded => {
                return Err(crate::plugin_sync_catchup::plugin_syncing_503_response());
            }
            agistack_plugins::CatchUpOutcome::AlreadyCurrent => {}
        }
    }
    let row = row_res.map_err(|err| status(err).into_response())?;
    match combo_response(uri.clone(), &access, row.modules, Some(&key)) {
        Ok(resp) => Ok(resp),
        Err(StatusCode::NOT_FOUND) if state.plugin_manager.is_cluster_mode() => {
            match crate::plugin_sync_catchup::try_data_plane_catchup(&state).await {
                agistack_plugins::CatchUpOutcome::Converged => {
                    let row2 = state
                        .plugin_manager
                        .ui_lease(&owner, &key, None)
                        .await
                        .map_err(|err| status(err).into_response())?;
                    combo_response(uri, &access, row2.modules, Some(&key))
                        .map_err(IntoResponse::into_response)
                }
                agistack_plugins::CatchUpOutcome::TimedOut
                | agistack_plugins::CatchUpOutcome::Degraded => {
                    Err(crate::plugin_sync_catchup::plugin_syncing_503_response())
                }
                agistack_plugins::CatchUpOutcome::AlreadyCurrent => {
                    Err(StatusCode::NOT_FOUND.into_response())
                }
            }
        }
        Err(code) => Err(code.into_response()),
    }
}
