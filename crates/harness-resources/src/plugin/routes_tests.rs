use super::*;

#[test]
fn only_an_initial_quota_rejection_is_a_rate_limit_response() {
    use agistack_core::ports::CoreError;

    let quota = CoreError::TurnQuotaExceeded("internal ledger details".into());
    assert!(crate::plugin::auth::admission_failure(&quota).is_some());
    let mid_turn_quota =
        CoreError::Harness("QUOTA_EXCEEDED: monthly token cap hit on step 2".into());
    assert!(
        crate::plugin::auth::admission_failure(&mid_turn_quota).is_none(),
        "mid-turn step quota exhaustion must never classify as zero-effect pre-dispatch admission failure"
    );
    let response = map_tenant_write_http_error(&quota, 500);
    assert_eq!(response.status, 429);
    assert_eq!(response.headers["cache-control"], "no-store");
    for (err, expected_status) in [
        (mid_turn_quota, 500),
        (
            CoreError::Harness("QUOTA_EXCEEDED: resuming a turn".into()),
            500,
        ),
        (CoreError::Llm("QUOTA_EXCEEDED: provider".into()), 500),
        (CoreError::Storage("lease expired".into()), 409),
        (CoreError::Storage("tenant ownership changed".into()), 403),
        (CoreError::Storage("session was deleted".into()), 404),
    ] {
        assert_eq!(
            map_tenant_write_http_error(&err, 500).status,
            expected_status
        );
    }
}

#[test]
fn session_list_resolves_hidden_presets_without_changing_stored_headers() {
    let presets = PresetCatalog::from_yaml_str(
        r#"
schema_version: 1
presets:
  - { id: builtin:planner, name: planner, display_name: Planner, enabled: true, discoverable: false }
  - { id: disabled, name: disabled, display_name: Disabled, enabled: false }
"#,
    )
    .unwrap();
    assert_eq!(presets.discoverable().count(), 0);
    for (recorded, available) in [
        (Some("builtin:planner"), Some(true)),
        (Some("planner"), Some(true)),
        (Some("disabled"), Some(false)),
        (Some("missing"), Some(false)),
        (None, None),
    ] {
        let header: SessionHeader = serde_json::from_value(json!({
            "session_id":"s", "tenant_id":"tenant", "format_version":3, "agent_preset":recorded,
            "created_at_ms":1, "updated_at_ms":2, "inherited_event_count":4
        }))
        .unwrap();
        let mut expected = json!(header);
        if let Some(value) = available {
            expected["agent_preset_available"] = json!(value);
        }
        assert_eq!(json!(session_summary(header, &presets)), expected);
    }
}

#[test]
fn session_auth_and_attachment_quota_errors_map_to_429_no_store() {
    use agistack_agent_runtime_contracts::SessionAuthError;
    use agistack_core::ports::CoreError;
    use agistack_plugin_sdk::native::PluginHttpBody;

    let session_resp =
        SessionAuthError::QuotaExceeded("sessions cap hit".into()).into_http_response();
    assert_eq!(session_resp.status, 429);
    assert_eq!(session_resp.headers["cache-control"], "no-store");
    let PluginHttpBody::Bytes(bytes) = session_resp.body else {
        panic!("expected buffered JSON error body");
    };
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"], "quota_exceeded");

    let att_resp = map_tenant_write_http_error(
        &CoreError::TurnQuotaExceeded("storage_bytes cap hit".into()),
        400,
    );
    assert_eq!(att_resp.status, 429);
    assert_eq!(att_resp.headers["cache-control"], "no-store");
}
