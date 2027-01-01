//! Select listing behavior without transferring app inventory, credentials
//! or operation arguments to the package.
use agistack_plugin_sdk::PluginError;
use serde_json::Value;

// Application IDs remain stable when the desktop language changes.
const ORDER: &str = "id";

pub fn dispatch(operation: &str, input: Value) -> Option<Value> {
    (operation == "cua.list_order" && input.is_null()).then(|| Value::from(ORDER))
}

pub fn tool_error(err: PluginError) -> PluginError {
    if err.code == "event_request"
        && (err.message.starts_with("CUA_HELPER_UNAVAILABLE:")
            || err
                .message
                .starts_with("NATIVE_HELPER_ERROR: cua_helper_spawn_failed:"))
    {
        PluginError::new("resource_unavailable", "helper unavailable")
    } else {
        err
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_failures_are_redacted_without_reclassifying_unknown_effects() {
        for reason in [
            "CUA_HELPER_UNAVAILABLE: private detail",
            "NATIVE_HELPER_ERROR: cua_helper_spawn_failed: /private/path",
        ] {
            let err = tool_error(PluginError::new("event_request", reason));
            assert_eq!(err.code, "resource_unavailable");
            assert_eq!(err.message, "helper unavailable");
        }
        for (code, message) in [
            ("permission_denied", "CUA_HELPER_UNAVAILABLE: unauthorized"),
            (
                "event_request",
                "CUA_OUTCOME_UNKNOWN: CUA_HELPER_UNAVAILABLE: failed",
            ),
            ("event_request", "INVALID_PARAMS: missing method"),
        ] {
            assert_eq!(tool_error(PluginError::new(code, message)).code, code);
        }
    }

    #[test]
    fn listing_uses_stable_ids_without_access_to_app_metadata() {
        assert_eq!(
            dispatch("cua.list_order", Value::Null),
            Some(Value::from("id"))
        );
        assert!(dispatch("cua.list_order", Value::from("app")).is_none());
        assert!(dispatch("cua.input", Value::Null).is_none());
    }
}
