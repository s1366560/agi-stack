use super::*;
use std::cell::RefCell;

#[derive(Default)]
struct Mock {
    ops: RefCell<Vec<Value>>,
    rebounds: RefCell<Vec<Value>>,
}

impl Port for Mock {
    async fn call(&self, op: Operation) -> Outcome<Value> {
        use Operation::*;
        self.ops.borrow_mut().push(json!(op));
        let driver = json!({"provider_id":"cubesandbox","display_name":"Cube","capabilities":SandboxProviderCapabilitiesDto::default(),"persistence_mode":"durable_volume"});
        let snapshot = json!({
            "vm_snapshot_id":"snap","workspace_id":"w","mode":"full","backend":"xfs",
            "remote_status":"ready","covers_external_volume":true,"attached_volume_ids_json":["v"],
            "created_at_ms":3,"cross_node_ready":true
        });
        let version = json!({
            "workspace_id":"w","version_id":"ver","version_kind":"git_commit","ref_value":"1234",
            "verified_durable":true,"summary_json":{"key":1},"created_at_ms":4
        });
        let ws = json!({
            "workspace_id":"w","tenant_id":"t","project_id":"p","owner_user_id":"u",
            "name":"Workspace","visibility":"private","provider_id":"cubesandbox","persistence_mode":"durable_volume",
            "mount_path":"/workspace","writeback_mode":"sync","lifecycle_state":"deleting",
            "persistence_status":"ok","created_at_ms":1,"updated_at_ms":2
        });
        let lease = json!({
            "sandbox_id":"s","tenant_id":"t","provider_id":"docker","session_id":"ss",
            "template_id":"img","state":"running","workdir":"/workspace","created_at_ms":1,"last_used_at_ms":2
        });
        Ok(match op {
            Inspect => {
                json!({"config":Configuration::default(),"capabilities":driver["capabilities"],"display_name":"Cube",
                "effective_provider":"cubesandbox","fallback_provider":"docker","fallback_enabled":true,
                "degraded":false,"has_key":true,"count":3})
            }
            Drivers => json!({"drivers":[driver],"active":"cubesandbox"}),
            ReadConfiguration => json!({"config":Configuration::default(),"revision":7}),
            Transition {
                revision, config, ..
            } => {
                assert_eq!(revision, 7);
                assert_eq!(config.idle_timeout_secs, 30);
                assert!(!config.fallback_enabled);
                assert_eq!(config.fallback_provider, None);
                driver
            }
            Probe { .. } => {
                json!({"provider_id":"cubesandbox","api_url":"https://example.test/private","healthy":true,"latency_ms":1})
            }
            Leases => json!([lease]),
            Pause { .. } | Destroy { .. } => Value::Null,
            Resume { .. } => lease,
            Workspaces { limit, .. } => {
                assert_eq!(limit, 500);
                json!([ws])
            }
            Workspace { .. } => ws,
            Snapshots { .. } => json!([snapshot]),
            CreateSnapshot { .. } => snapshot,
            Versions { .. } => json!([version]),
            RecordVersion { .. } => version,
            Recover { .. } => {
                json!({"workspace_id":"w","recovered":true,"lifecycle_state":"ready"})
            }
            ReleaseWorkspace { .. } => {
                json!({"workspace_id":"w","lifecycle_state":"deleting","gc_pending":true,"destroyed_sandbox_ids":[],"message":"pending"})
            }
        })
    }

    async fn rebound(&self, payload: Value) {
        self.rebounds.borrow_mut().push(payload);
    }
}

fn request(method: &str, path: &str, body: Value) -> Request {
    Request {
        method: method.into(),
        plugin_id: crate::CLOUD_SANDBOX_PLUGIN_ID.into(),
        relative_path: path.into(),
        full_path: path.into(),
        query: [("limit".into(), "1000".into())].into(),
        path_params: [
            ("workspace_id".into(), "w".into()),
            ("sandbox_id".into(), "s".into()),
        ]
        .into(),
        headers: Default::default(),
        trace_id: "test".into(),
        body: serde_json::to_vec(&body).unwrap(),
        principal: agistack_plugin_sdk::CallContext {
            tenant_id: "t".into(),
            user_id: "u".into(),
            role: "owner".into(),
        },
    }
}

#[tokio::test]
async fn every_signed_route_is_implemented_by_the_guest() {
    let host = Mock::default();
    for route in crate::manifest().routes {
        let method = route.method.as_str();
        let body = match route.path.as_str() {
            "/configure" => json!({"persistence_mode":"durable_volume","idle_timeout_secs":1}),
            "/test" => json!({"active_provider":"cubesandbox"}),
            p if p.ends_with("/versions") => {
                json!({"version_kind":"git_commit","ref_value":"1234"})
            }
            p if p.ends_with("/recover") => {
                json!({"reason":"audit","confirm_cube_master_checked":true})
            }
            _ => json!({}),
        };
        let reply = dispatch(request(method, &route.path, body), &host)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&reply.body).unwrap();
        assert!((200..300).contains(&reply.status), "{route:?} {value:?}");
        match (method, route.path.as_str()) {
            ("POST", "/test") => assert_eq!(value["target"], "https://example.test"),
            ("GET", "/workspaces/{workspace_id}") => {
                assert_eq!(value["workspace"]["gc_pending"], true);
                assert_eq!(value["vm_snapshots"][0]["cross_node_ready"], false);
                assert_eq!(value["vm_snapshots"][0]["covers_external_volume"], false);
                assert_eq!(value["vm_snapshots"][0]["remote_status"], "local_only");
                assert_eq!(value["volume_versions"][0]["summary"]["key"], 1);
            }
            ("DELETE", "/workspaces/{workspace_id}") => assert_eq!(reply.status, 202),
            ("POST", p) if p.ends_with("/snapshots") || p.ends_with("/versions") => {
                assert_eq!(reply.status, 201)
            }
            _ => {}
        }
    }
    assert_eq!(host.rebounds.borrow().len(), 1);
}

#[tokio::test]
async fn invalid_mutations_do_not_reach_a_driver() {
    for (path, body) in [
        (
            "/configure",
            json!({"persistence_mode":"durable_volume","fallback_provider":"docker"}),
        ),
        (
            "/configure",
            json!({"persistence_mode":"durable_volume","lifecycle":"ephemeral"}),
        ),
        (
            "/workspaces/w/versions",
            json!({"version_kind":"bad","ref_value":"1234"}),
        ),
        ("/workspaces/w/snapshots", json!({"mode":"bad"})),
        ("/test", json!({})),
    ] {
        let host = Mock::default();
        let result = dispatch(request("POST", path, body), &host)
            .await
            .unwrap_err();
        assert_eq!(result.status, 400);
        assert!(host
            .ops
            .borrow()
            .iter()
            .all(|o| o["op"] == "read_configuration"));
        assert!(host.rebounds.borrow().is_empty());
    }
    let quota = failure(Failure::Quota, "quota".into());
    assert_eq!(quota.status, 429);
    assert_eq!(quota.headers["cache-control"], "no-store");
}
