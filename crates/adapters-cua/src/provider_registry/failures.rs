//! Public failure codes for native, direct and nested QuickJS operations.
//! Only structured helper kinds determine whether an action was dispatched.
use crate::{CuaError, DshCuaError};

const REFUSALS: &[(&str, &str)] = &[
    ("invalid_context", "NATIVE_HELPER_ERROR"),
    ("session_owner_mismatch", "NATIVE_HELPER_ERROR"),
    ("invalid_session", "NATIVE_HELPER_ERROR"),
    ("invalid_selector", "INVALID_PARAMS"),
    ("app_unavailable", "APP_NOT_RUNNING"),
    ("app_not_installed", "APP_NOT_INSTALLED"),
    ("app_ambiguous", "APP_AMBIGUOUS"),
    ("invalid_app_handle", "INVALID_APP_HANDLE"),
    ("permission_required", "NATIVE_HELPER_ERROR"),
    ("desktop_locked", "DESKTOP_LOCKED"),
    ("desktop_unavailable", "DESKTOP_UNAVAILABLE"),
    ("target_access_denied", "APP_TARGET_MISMATCH"),
    ("unsupported", "UNSUPPORTED_OPERATION"),
    ("ax_unavailable", "AX_UNAVAILABLE"),
    ("invalid_window", "INVALID_WINDOW"),
    ("ambiguous_window", "AMBIGUOUS_WINDOW"),
    ("stale_window", "STALE_WINDOW"),
    ("screenshot_required", "SCREENSHOT_REQUIRED"),
    ("invalid_point", "INVALID_PARAMS"),
    ("out_of_bounds", "INVALID_PARAMS"),
    ("ambiguous_hit", "AMBIGUOUS_HIT"),
    ("no_focus", "NO_FOCUS"),
    ("invalid_element", "INVALID_ELEMENT"),
    ("stale_element", "STALE_ELEMENT"),
    ("not_pressable", "NOT_PRESSABLE"),
    ("invalid_value", "INVALID_PARAMS"),
    ("missing_text", "INVALID_PARAMS"),
    ("invalid_selection", "INVALID_PARAMS"),
];

pub(crate) fn public_failure(code: &str) -> bool {
    REFUSALS.iter().any(|(_, allowed)| *allowed == code)
        || matches!(
            code,
            "APP_ACCESS_DENIED"
                | "APP_CONSENT_REQUIRED"
                | "APP_TARGET_FORBIDDEN"
                | "APP_NOT_AVAILABLE"
                | "AUTOMATION_PAUSED"
                | "STALE_SNAPSHOT"
                | "CUA_ACCESSIBILITY_REQUIRED"
                | "CUA_SCREEN_RECORDING_REQUIRED"
                | "CUA_APP_CONSENT_REQUIRED"
                | "CUA_HELPER_UNAVAILABLE"
                | "CUA_OUTCOME_UNKNOWN"
                | "CUA_PERMISSION_CONFLICT"
                | "INVALID_PROVIDER_RESPONSE"
                | "SYSTEM_INPUT_BLOCKED"
        )
}

pub(super) fn native_error(err: CuaError) -> DshCuaError {
    let message = err.to_string();
    match err {
        CuaError::Request { kind, .. } => {
            if let Some((_, code)) = REFUSALS.iter().find(|(key, _)| *key == kind) {
                return DshCuaError::new(code, message).rejected();
            }
            if matches!(
                kind.as_str(),
                "launch_unconfirmed" | "ax_press_failed" | "ax_write_failed"
            ) {
                return DshCuaError::new("CUA_OUTCOME_UNKNOWN", message);
            }
        }
        CuaError::OutcomeUnknown(_) => return DshCuaError::new("CUA_OUTCOME_UNKNOWN", message),
        CuaError::HelperSpawnFailed(_) => {
            return DshCuaError::new("NATIVE_HELPER_ERROR", message).rejected();
        }
        _ => {}
    }
    DshCuaError::new("NATIVE_HELPER_ERROR", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_certainty_and_recovery_are_bound_to_kind_not_untrusted_text() {
        for (kind, expected, rejected) in [
            ("app_unavailable", "APP_NOT_RUNNING", true),
            ("app_not_installed", "APP_NOT_INSTALLED", true),
            ("app_ambiguous", "APP_AMBIGUOUS", true),
            ("desktop_locked", "DESKTOP_LOCKED", true),
            ("stale_element", "STALE_ELEMENT", true),
            ("screenshot_required", "SCREENSHOT_REQUIRED", true),
            ("ax_write_failed", "CUA_OUTCOME_UNKNOWN", false),
            ("ax_press_failed", "CUA_OUTCOME_UNKNOWN", false),
            ("launch_unconfirmed", "CUA_OUTCOME_UNKNOWN", false),
            ("unknown", "NATIVE_HELPER_ERROR", false),
        ] {
            let error = native_error(CuaError::from_rpc_kind(
                kind,
                "APP_CONSENT_REQUIRED: stale_element",
            ));
            assert_eq!(error.code, expected);
            assert_eq!(error.rejected, rejected);
            assert!(error.message.contains(kind));
            assert!(public_failure(expected));
        }
    }
}
