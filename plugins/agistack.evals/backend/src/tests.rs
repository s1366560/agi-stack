use super::*;
use agistack_plugin_sdk::CallContext;
use serde_json::json;

fn request(method: &str, path: &str) -> PluginHttpRequest {
    PluginHttpRequest {
        method: method.into(),
        plugin_id: ID.into(),
        relative_path: path.into(),
        full_path: String::new(),
        path_params: Default::default(),
        query: Default::default(),
        headers: Default::default(),
        body: Vec::new(),
        principal: CallContext {
            tenant_id: "tenant".into(),
            user_id: "admin".into(),
            role: "admin".into(),
        },
        trace_id: String::new(),
    }
}

#[test]
fn standalone_delivery_and_commands_match_the_declared_authority() {
    let manifest = manifest();
    manifest.validate().unwrap();
    assert_eq!(manifest.schema_version, "3.0");
    assert_eq!(
        manifest.delivery.as_ref().unwrap().provides["capability:evals"],
        1
    );
    assert!(manifest
        .permissions
        .required
        .iter()
        .all(|cap| !cap.contains("host.service.")));
    assert!(manifest.requires_resource_rpc());
    let mut operations = std::collections::BTreeSet::new();
    for route in manifest.routes {
        let (op, perm) = operation(&route.method, &route.path).unwrap();
        assert_eq!(route.permission.as_deref(), Some(perm));
        let mut req = request(&route.method, &route.path.replace("{id}", "receipt-1"));
        if route.path.contains("{id}") {
            req.path_params.insert("id".into(), "receipt-1".into());
        }
        assert_eq!(plan(&req).unwrap(), op);
        assert!(operations.insert(op));
    }
    assert_eq!(operations.len(), 15);
}

#[test]
fn a_guest_can_decline_mismatched_receipts_and_never_processes_a_secret() {
    let mut req = request("POST", "/runs/one/retry");
    req.path_params.insert("id".into(), "another".into());
    assert_eq!(plan(&req).unwrap_err().status, 400);
    req.path_params.insert("id".into(), "one".into());
    req.body = json!({"request_id":"again", "user_id":"other"})
        .to_string()
        .into_bytes();
    assert_eq!(plan(&req).unwrap_err().status, 400);
    req.body = json!({"request_id":"again"}).to_string().into_bytes();
    assert_eq!(plan(&req).unwrap(), "retry_run");
    let mut credential = request("POST", "/credentials");
    credential.body = br#"{"provider":"openai","api_key":"fixture"}"#.to_vec();
    assert_eq!(plan(&credential).unwrap_err().status, 503);
    credential.body.clear();
    credential.principal.role = "member".into();
    assert_eq!(plan(&credential).unwrap_err().status, 403);
}
