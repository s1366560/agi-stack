use super::*;
use std::cell::RefCell;

#[derive(Default)]
struct Fake {
    target: ExecutionTarget,
    commands: RefCell<Vec<Value>>,
}

impl Port for Fake {
    async fn call(&self, op: Operation) -> Reply {
        self.commands.borrow_mut().push(json!(op));
        let status = CloudConnectionStatusDto::default();
        let task = json!({
            "task_id":"t","idempotency_key":"k","tenant_id":"a","user_id":"user","target_device_id":"d",
            "prompt":"hello","status":"running","created_at_ms":1,"updated_at_ms":2,
        });
        Ok(match op {
            Operation::Metrics => json!({"connection":status,"active":1,"dropped":0}),
            Operation::Bind | Operation::Unbind => json!(status),
            Operation::Presence => json!({
                "device_id":"d","tenant_id":"a","user_id":"user","device_name":"Browser","kind":"web",
                "platform":"web","arch":"","app_version":"1","capabilities":[],"workspaces":[],
                "status":"online","connected_at_ms":1,"last_seen_at_ms":1,"active_tasks":0,
            }),
            Operation::Peers => json!([]),
            Operation::Forget { .. } => json!(true),
            Operation::Enqueue { .. } | Operation::Receipt { .. } | Operation::Cancel { .. } => {
                task
            }
            Operation::Receipts => json!([task]),
            Operation::Resolve { .. } | Operation::Forward => Value::Null,
            Operation::Target { .. } => json!(self.target),
            Operation::Assign { target, .. } => json!(target),
            Operation::Model { .. } => json!({"mode":"remote"}),
            Operation::Send { .. } | Operation::Poll { .. } | Operation::Control { .. } => {
                json!({"task_id":"t"})
            }
        })
    }
}

#[tokio::test]
async fn local_execution_yields_but_a_remote_turn_never_falls_through() {
    let local = Fake::default();
    let dispatch = "agent.execution.dispatch";
    let control = "agent.execution.control";
    let turn = json!({"session_id":"s","message":"hello"});
    assert_eq!(
        event(&local, dispatch, "a", turn.clone()).await.unwrap(),
        Value::Null
    );
    assert_eq!(local.commands.borrow().len(), 1);
    let remote = Fake {
        target: ExecutionTarget::Cloud,
        ..Default::default()
    };
    for bad in [
        json!({"session_id":"s","tenant_id":"other"}),
        json!({"session_id":"s","has_overrides":true}),
        json!({"session_id":"s","attachment_ids":["file"]}),
        json!({"session_id":"s","operation_id":12}),
    ] {
        assert!(event(&remote, dispatch, "a", bad).await.is_err());
    }
    assert!(remote.commands.borrow().iter().all(|c| c["op"] == "target"));
    assert_eq!(
        event(&remote, dispatch, "a", turn).await.unwrap()["task_id"],
        "t"
    );
    assert_eq!(remote.commands.borrow().last().unwrap()["op"], "send");
    assert!(event(
        &remote,
        control,
        "a",
        json!({"session_id":"s","action":"cancel","expected_turn":"wrong"})
    )
    .await
    .is_err());
    let query =
        json!({"session_id":"s","action":"query_operation","operation_id":"o","task_id":"t"});
    assert_eq!(
        event(&remote, control, "a", query).await.unwrap()["task_id"],
        "t"
    );
    assert_eq!(remote.commands.borrow().last().unwrap()["op"], "poll");
}

#[tokio::test]
async fn tools_extend_catalog_and_use_receipt_transport() {
    let port = Fake::default();
    let catalog = event(
        &port,
        "tools.catalog",
        "a",
        json!({"tools":[{"name":"existing"}]}),
    )
    .await
    .unwrap();
    let tools = catalog["payload"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[1]["name"], "list_user_devices");
    assert_eq!(tools[2]["name"], "dispatch_device_task");
    let reply = event(
        &port,
        "tools.invoke.dispatch_device_task",
        "a",
        json!({"arguments":{"device_id":"d","prompt":"hello"}}),
    )
    .await
    .unwrap();
    assert!(reply["output"].as_str().unwrap().contains("task_id"));
    event(&port, "wire.stream_frame", "a", json!({}))
        .await
        .unwrap();
    assert_eq!(port.commands.borrow().last().unwrap()["op"], "forward");
}

#[tokio::test]
async fn every_http_route_is_handled_with_the_signed_contract() {
    let port = Fake::default();
    let manifest = crate::manifest();
    assert_eq!(manifest.routes.len(), 16);
    assert_eq!(manifest.schema_version, "3.0");
    for r in manifest.routes {
        if r.method == "WS" {
            assert_eq!(r.path, "/device-tunnel");
            continue;
        }
        let req=Request {
            method:r.method,plugin_id:crate::CLOUD_EDGE_PLUGIN_ID.into(),relative_path:r.path,
            full_path:String::new(),trace_id:String::new(),query:Default::default(),headers:Default::default(),
            path_params:[("device_id".into(),"d".into()),("task_id".into(),"t".into()),("session_id".into(),"s".into())].into(),
            body:serde_json::to_vec(&json!({"cloud_url":"https://example.test","device_id":"d","device_name":"Browser","mode":"local","prompt":"hello"})).unwrap(),
            principal:agistack_plugin_sdk::CallContext {tenant_id:"a".into(),user_id:"user".into(),role:"member".into()},
        };
        let response = render(route(&req, &port).await);
        assert_eq!(response.status, 200, "{} {}", req.method, req.relative_path);
        assert_eq!(response.headers["cache-control"], "no-store");
    }
}
