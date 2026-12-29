#![cfg(feature = "in-host")]
mod support;

use serde_json::{json, Value};
use support::{call_route, invoke_desktop_tool, make_action, parse_json, setup_opensky};

#[tokio::test]
async fn starting_again_never_replaces_the_recorded_draft() {
    let h = setup_opensky(None, &[]).await;
    let start = || {
        call_route(
            &h.kernel,
            "POST",
            "/learning/start",
            Some(json!({"name": "daily"})),
        )
    };
    let (left, right) = tokio::join!(start(), start());
    let mut statuses = [left.status, right.status];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    h.bridge.set_handler(std::sync::Arc::new(|method, _, _| {
        if method == "consent.request" {
            return Ok(json!({"approved":true}));
        }
        Ok(json!({"ok":true}))
    }));
    let mut action = make_action("type", "none");
    action.text = Some("not retained".into());
    invoke_desktop_tool(&h.kernel, vec![action]).await.unwrap();
    let other = call_route(
        &h.kernel,
        "POST",
        "/command",
        Some(json!({"text": "/learn start another"})),
    )
    .await;
    assert_eq!(other.status, 409);
    let original: Value =
        parse_json(&call_route(&h.kernel, "POST", "/learning/review", None).await);
    assert_eq!(original["name"], "daily");
    assert_eq!(original["steps"], json!(["type {{input_1}}"]));
    assert!((1..=300).contains(&original["remaining_seconds"].as_u64().unwrap()));
    assert!(original["revision"].is_string());
    let save = || {
        call_route(
            &h.kernel,
            "POST",
            "/learning/save",
            Some(json!({"expected_revision": original["revision"]})),
        )
    };
    let (left, right) = tokio::join!(save(), save());
    assert_eq!(
        [left.status, right.status]
            .iter()
            .filter(|&&s| s == 200)
            .count(),
        1
    );
    assert_eq!(start().await.status, 200);
}

#[tokio::test]
async fn stale_save_and_cancel_leave_the_new_draft_intact() {
    let h = setup_opensky(None, &[]).await;
    let start = || {
        call_route(
            &h.kernel,
            "POST",
            "/learning/start",
            Some(json!({"name":"daily"})),
        )
    };
    let original: Value = parse_json(&start().await);
    let stale = json!({"expected_revision": original["revision"], "lines": ["wait 1"]});
    assert_eq!(
        call_route(&h.kernel, "POST", "/stop", None).await.status,
        200
    );
    assert_eq!(start().await.status, 200);
    for path in ["/learning/save", "/learning/cancel"] {
        assert_eq!(call_route(&h.kernel, "POST", path, None).await.status, 409);
        assert_eq!(
            call_route(&h.kernel, "POST", path, Some(stale.clone()))
                .await
                .status,
            409
        );
    }
    let draft: Value = parse_json(&call_route(&h.kernel, "POST", "/learning/review", None).await);
    assert_ne!(draft["revision"], original["revision"]);
    assert_eq!(
        call_route(
            &h.kernel,
            "POST",
            "/learning/cancel",
            Some(json!({"expected_revision": draft["revision"]}))
        )
        .await
        .status,
        200
    );
    assert_eq!(start().await.status, 200);
}

#[tokio::test]
async fn running_or_changed_workflows_are_protected_from_deletion() {
    let h = setup_opensky(None, &[]).await;
    let create = call_route(
        &h.kernel,
        "POST",
        "/workflows",
        Some(json!({"name":"daily","lines":["wait for missing-control"]})),
    )
    .await;
    assert_eq!(create.status, 200);
    let status: Value = parse_json(&call_route(&h.kernel, "GET", "/status", None).await);
    assert_eq!(status["guarded_workflow_writes"], true);
    let saved: Value = parse_json(&create);
    let reviewed = |version| {
        json!({
            "workflow_id": "daily", "expected_version": version,
            "expected_created_at_ms": saved["created_at_ms"],
        })
    };
    let id = "/workflows/daily";
    let checked = "/workflows/@checked";
    let run = call_route(&h.kernel, "POST", "/workflows/daily/run", None);
    let manage = async {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let status: Value =
                    parse_json(&call_route(&h.kernel, "GET", "/status", None).await);
                if status["active_workflow_id"] == "daily" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("workflow is running");
        assert_eq!(
            call_route(&h.kernel, "DELETE", checked, Some(reviewed(1)))
                .await
                .status,
            409
        );
        assert_eq!(
            call_route(&h.kernel, "POST", "/stop", None).await.status,
            200
        );
    };
    let _ = tokio::join!(run, manage);
    assert_eq!(
        call_route(&h.kernel, "PUT", id, Some(json!({"name":"renamed"})))
            .await
            .status,
        200
    );
    for (path, body) in [
        (id, None),
        (id, Some(reviewed(2))),
        (checked, None),
        (
            checked,
            Some(json!({"workflow_id":"daily","expected_version":2})),
        ),
        (
            checked,
            Some(json!({"workflow_id":"daily","expected_version":2,"expected_created_at_ms":0})),
        ),
        (checked, Some(reviewed(1))),
    ] {
        let response = call_route(&h.kernel, "DELETE", path, body).await;
        assert_eq!(response.status, 409);
        assert_eq!(call_route(&h.kernel, "GET", id, None).await.status, 200);
    }
    // This reserved segment cannot select a workflow in a pre-guard host.
    assert_eq!(
        call_route(&h.kernel, "GET", checked, None).await.status,
        400
    );
    let result = call_route(&h.kernel, "DELETE", checked, Some(reviewed(2))).await;
    assert_eq!(result.status, 200);
    assert_eq!(
        parse_json::<Value>(&result),
        json!({"id":"daily","deleted":true})
    );
    assert_eq!(call_route(&h.kernel, "GET", id, None).await.status, 404);
}
