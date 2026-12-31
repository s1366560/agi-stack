use super::*;

fn require_retirement_admin(
    state: &ApiState,
    principal: &PrincipalContext,
) -> Result<(), (StatusCode, Json<Value>)> {
    require_plugin_admin(state, principal, HOST_PERM_PLUGINS_MANAGE)?;
    require_perm(state, principal, HOST_PERM_PERMISSIONS_MANAGE)
}

pub(super) async fn plugin_retirements(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Vec<PluginRetirementDto>>, (StatusCode, Json<Value>)> {
    require_retirement_admin(&state, &principal)?;
    let rows = state
        .plugin_manager
        .plugin_retirements()
        .await
        .map_err(lifecycle_error)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| PluginRetirementDto {
                plugin_id: row.plugin_id,
                version: row.version,
                generation: row.generation,
                state: row.state.to_owned(),
                data_scope: if state.plugin_manager.is_cluster_mode() {
                    "plugin_kv_all_cluster_tenants"
                } else {
                    "plugin_kv_all_local_tenants"
                }
                .to_owned(),
                tenants: row.counts.map(|(tenants, _)| tenants),
                keys: row.counts.map(|(_, keys)| keys),
            })
            .collect(),
    ))
}

pub(super) async fn retry_retirement(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Path((id, generation)): Path<(String, String)>,
) -> Result<Json<bool>, (StatusCode, Json<Value>)> {
    let result = async {
        require_retirement_admin(&state, &ctx.principal)?;
        state
            .plugin_manager
            .retry_retirement(&id, &generation)
            .await
            .map_err(lifecycle_error)?;
        Ok(Json(true))
    }
    .await;
    ctx.audit_plugin(&state, "plugin.retirement.retry", &id, json!({}), result)
        .await
}

pub(super) async fn delete_plugin_data(
    State(state): State<ApiState>,
    ctx: AuditedPrincipal,
    Path(id): Path<String>,
    Json(req): Json<PluginDataDeletionRequest>,
) -> Result<Json<bool>, (StatusCode, Json<Value>)> {
    let result = async {
        require_retirement_admin(&state, &ctx.principal)?;
        if req.confirm_plugin_id != id {
            return Err(bad_request("plugin_manager/confirmation_required".into()));
        }
        state
            .plugin_manager
            .delete_retained_data(
                &id,
                &req.generation,
                req.expected_tenants,
                req.expected_keys,
            )
            .await
            .map_err(lifecycle_error)?;
        Ok(Json(true))
    }
    .await;
    ctx.audit_plugin(
        &state,
        "plugin.data.delete",
        &id,
        json!({"tenants":req.expected_tenants,"keys":req.expected_keys}),
        result,
    )
    .await
}

pub(super) async fn adapter_usage(
    State(state): State<ApiState>,
    Extension(principal): Extension<PrincipalContext>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_plugin_admin(&state, &principal, HOST_PERM_PLUGINS_INSPECT)?;
    state
        .plugin_manager
        .adapter_usage()
        .await
        .map(Json)
        .map_err(lifecycle_error)
}
