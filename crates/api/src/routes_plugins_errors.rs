use super::*;

pub(super) fn lifecycle_error(message: String) -> (StatusCode, Json<Value>) {
    if let Some(mapped) = map_cluster_write_error(&message) {
        return mapped;
    }
    match message.as_str() {
        "plugin_manager/row_conflict"
        | "plugin_manager/commit_in_progress"
        | "plugin_manager/retirement_conflict"
        | "plugin_manager/shared_storage_retirement_requires_coordination" => {
            (StatusCode::CONFLICT, Json(json!({"error":message})))
        }
        "plugin_manager/cleanup_pending" => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":message})),
        ),
        PATCH_CONFLICT
        | "CONFIG_SAVE_FAILED"
        | "CONFIG_RECOVERY_PENDING"
        | "CONFIG_VAULT_ERROR"
        | "CONFIG_CONFLICT"
        | "CONFIG_APPLY_FAILED" => config_error(message),
        _ => bad_request(message),
    }
}

pub(super) fn config_error(message: String) -> (StatusCode, Json<Value>) {
    use agistack_contracts::recovery::{FailureDomain, FailureInfo};
    if let Some(mapped) = map_cluster_write_error(&message) {
        return mapped;
    }
    if message == PATCH_CONFLICT {
        let failure = FailureInfo::new(FailureDomain::Configuration, "PATCH_REVISION_CONFLICT");
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": PATCH_CONFLICT, "failure": failure })),
        );
    }
    let (status, code) = match message.as_str() {
        "CONFIG_CONFLICT" => (StatusCode::CONFLICT, "CONFIG_CONFLICT"),
        "CONFIG_SAVE_FAILED" => (StatusCode::INTERNAL_SERVER_ERROR, "CONFIG_SAVE_FAILED"),
        "CONFIG_VAULT_ERROR" => (StatusCode::SERVICE_UNAVAILABLE, "CONFIG_VAULT_ERROR"),
        "CONFIG_RECOVERY_PENDING" => (StatusCode::SERVICE_UNAVAILABLE, "CONFIG_RECOVERY_PENDING"),
        "CONFIG_APPLY_FAILED" => (StatusCode::BAD_REQUEST, "CONFIG_APPLY_FAILED"),
        msg if msg.ends_with(" not found") => (StatusCode::NOT_FOUND, "PLUGIN_NOT_FOUND"),
        _ => (StatusCode::BAD_REQUEST, "CONFIG_INVALID"),
    };
    let failure = FailureInfo::new(FailureDomain::Configuration, code);
    (status, Json(json!({ "error": code, "failure": failure })))
}
