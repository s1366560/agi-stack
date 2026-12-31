use super::*;
use agistack_runtime::{
    EventHandleSpec, PluginIntervalSpec, PluginManifestV2, PluginRuntimeKind, ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TestTaskPlugin {
    manifest: PluginManifestV2,
    api_slot: Arc<Mutex<Option<agistack_runtime::ScopedHostApi>>>,
    cancelled_events: Arc<Mutex<Vec<Value>>>,
    branch_active: Arc<AtomicUsize>,
    branch_peak: Arc<AtomicUsize>,
    interval_hits: Arc<AtomicUsize>,
}

#[async_trait]
impl ZeroPrivilegePlugin for TestTaskPlugin {
    fn manifest(&self) -> PluginManifestV2 {
        self.manifest.clone()
    }

    async fn activate(&self, host: &agistack_runtime::ScopedHostApi) -> RuntimeResult<()> {
        *self.api_slot.lock().unwrap() = Some(host.clone());
        let cancelled = Arc::clone(&self.cancelled_events);
        let active = Arc::clone(&self.branch_active);
        let peak = Arc::clone(&self.branch_peak);
        let hits = Arc::clone(&self.interval_hits);

        host.events_handle(
            "demo.work.step",
            Arc::new(|env| {
                Box::pin(async move {
                    let sleep_ms = env.payload["sleep_ms"].as_u64().unwrap_or(10);
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    Ok(json!({ "done": env.payload["value"] }))
                })
            }),
        )?;
        host.events_handle(
            "demo.work.cancel",
            Arc::new(move |env| {
                let cancelled = Arc::clone(&cancelled);
                Box::pin(async move {
                    cancelled.lock().unwrap().push(env.payload);
                    Ok(json!({ "acked": true }))
                })
            }),
        )?;
        host.events_handle(
            "demo.work.branch",
            Arc::new(move |env| {
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                Box::pin(async move {
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    let delay = env.payload["delay_ms"].as_u64().unwrap_or(10);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!({ "out": env.payload["id"] }))
                })
            }),
        )?;
        if self
            .manifest
            .events
            .handles
            .iter()
            .any(|h| h.topic == "demo.interval.tick")
        {
            host.events_handle(
                "demo.interval.tick",
                Arc::new(move |_| {
                    let hits = Arc::clone(&hits);
                    Box::pin(async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({ "ok": true }))
                    })
                }),
            )?;
        }
        agistack_ptc_wasm::wasm_module::start_declarative_intervals(host);
        Ok(())
    }
}

fn task_plugin_manifest(with_interval: bool) -> PluginManifestV2 {
    let mut m = PluginManifestV2::new(
        "demo.tasks",
        "Demo Tasks",
        "0.1.0",
        PluginRuntimeKind::WasmModule,
    );
    m.schema_version = agistack_runtime::PLUGIN_SCHEMA_VERSION_V2_1.into();
    m.runtime.entry = Some("backend/plugin.wasm".into());
    m.permissions.required = vec![
        CAP_TASK.to_owned(),
        "event:handle:demo.work.step".to_owned(),
        "event:handle:demo.work.cancel".to_owned(),
        "event:handle:demo.work.branch".to_owned(),
    ];
    for topic in ["demo.work.step", "demo.work.cancel", "demo.work.branch"] {
        m.events.handles.push(EventHandleSpec {
            topic: topic.into(),
            description: "test handler".into(),
            input_schema: None,
            output_schema: None,
        });
    }
    if with_interval {
        m.permissions
            .required
            .push("event:handle:demo.interval.tick".into());
        m.events.handles.push(EventHandleSpec {
            topic: "demo.interval.tick".into(),
            description: "interval handler".into(),
            input_schema: None,
            output_schema: None,
        });
        m.runtime.intervals.push(PluginIntervalSpec {
            id: "watcher".into(),
            topic: "demo.interval.tick".into(),
            interval_ms: 1000,
        });
    }
    m
}

#[tokio::test]
async fn spawn_cancel_and_fan_out_enforce_bounds_and_deterministic_order() {
    let kernel = HostKernel::new("desktop");
    register(&kernel, None).unwrap();

    let api_slot = Arc::new(Mutex::new(None));
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let branch_active = Arc::new(AtomicUsize::new(0));
    let branch_peak = Arc::new(AtomicUsize::new(0));
    let interval_hits = Arc::new(AtomicUsize::new(0));

    let plugin = Arc::new(TestTaskPlugin {
        manifest: task_plugin_manifest(false),
        api_slot: Arc::clone(&api_slot),
        cancelled_events: Arc::clone(&cancelled),
        branch_active: Arc::clone(&branch_active),
        branch_peak: Arc::clone(&branch_peak),
        interval_hits: Arc::clone(&interval_hits),
    });
    kernel.mount_plugin(plugin, None, None).await.unwrap();
    let api = api_slot.lock().unwrap().clone().unwrap();
    let owner = PrincipalContext::local_desktop();

    // 1. Fan-out preserves input ordering even when earlier items sleep longer than later items,
    //    and enforces max_concurrency strictly.
    let fan_reply = api
        .events_request(
            &owner,
            HOST_TASK,
            json!({
                "op": "fan_out",
                "topic": "demo.work.branch",
                "max_concurrency": 2,
                "timeout_ms": 5000,
                "items": [
                    { "id": "first", "delay_ms": 60 },
                    { "id": "second", "delay_ms": 10 },
                    { "id": "third", "delay_ms": 30 },
                    { "id": "fourth", "delay_ms": 5 }
                ]
            }),
        )
        .await
        .unwrap();
    let results = fan_reply["results"].as_array().unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results[0]["value"]["out"], "first");
    assert_eq!(results[1]["value"]["out"], "second");
    assert_eq!(results[2]["value"]["out"], "third");
    assert_eq!(results[3]["value"]["out"], "fourth");
    assert!(branch_peak.load(Ordering::SeqCst) <= 2);

    // 2. Rejects max_concurrency > 4 and undeclared/host topics fail-closed.
    assert!(api
        .events_request(
            &owner,
            HOST_TASK,
            json!({
                "op": "fan_out",
                "topic": "demo.work.branch",
                "max_concurrency": 5,
                "items": [{ "id": "x" }]
            }),
        )
        .await
        .is_err());
    assert!(api
        .events_request(
            &owner,
            HOST_TASK,
            json!({
                "op": "spawn",
                "task_id": "bad-topic",
                "topic": "host.something",
                "payload": {}
            }),
        )
        .await
        .is_err());

    // 3. Spawn + cancel delivers on_cancel_topic with reason = "cancelled".
    let spawned = api
        .events_request(
            &owner,
            HOST_TASK,
            json!({
                "op": "spawn",
                "task_id": "bg-1",
                "topic": "demo.work.step",
                "on_cancel_topic": "demo.work.cancel",
                "delay_ms": 5000,
                "payload": { "value": "hello" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(spawned["spawned"], true);

    let cancel_res = api
        .events_request(
            &owner,
            HOST_TASK,
            json!({ "op": "cancel", "task_id": "bg-1" }),
        )
        .await
        .unwrap();
    assert_eq!(cancel_res["cancelled"], true);

    tokio::time::sleep(Duration::from_millis(60)).await;
    let received = cancelled.lock().unwrap().clone();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["task_id"], "bg-1");
    assert_eq!(received[0]["reason"], "cancelled");
}

#[tokio::test]
async fn declarative_interval_runs_while_active_and_stops_on_unmount() {
    let kernel = HostKernel::new("desktop");
    let api_slot = Arc::new(Mutex::new(None));
    let interval_hits = Arc::new(AtomicUsize::new(0));
    let plugin = Arc::new(TestTaskPlugin {
        manifest: task_plugin_manifest(true),
        api_slot: Arc::clone(&api_slot),
        cancelled_events: Arc::new(Mutex::new(Vec::new())),
        branch_active: Arc::new(AtomicUsize::new(0)),
        branch_peak: Arc::new(AtomicUsize::new(0)),
        interval_hits: Arc::clone(&interval_hits),
    });
    let fiber = kernel.mount_plugin(plugin, None, None).await.unwrap();

    // Wait just over 1s for the first tick.
    tokio::time::sleep(Duration::from_millis(1250)).await;
    let hits_before_unmount = interval_hits.load(Ordering::SeqCst);
    assert!(
        hits_before_unmount >= 1,
        "expected declarative interval to fire at least once while mounted"
    );

    fiber.dispose().await;
    let after_unmount = interval_hits.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert_eq!(
        interval_hits.load(Ordering::SeqCst),
        after_unmount,
        "declarative interval must stop immediately after unmount"
    );
}

#[tokio::test]
async fn task_ids_are_tenant_isolated_and_cancel_respawn_prevents_aba_cleanup() {
    let kernel = HostKernel::new("desktop");
    register(&kernel, None).unwrap();

    let api_slot = Arc::new(Mutex::new(None));
    let cancelled = Arc::new(Mutex::new(Vec::new()));
    let plugin = Arc::new(TestTaskPlugin {
        manifest: task_plugin_manifest(false),
        api_slot: Arc::clone(&api_slot),
        cancelled_events: Arc::clone(&cancelled),
        branch_active: Arc::new(AtomicUsize::new(0)),
        branch_peak: Arc::new(AtomicUsize::new(0)),
        interval_hits: Arc::new(AtomicUsize::new(0)),
    });
    kernel.mount_plugin(plugin, None, None).await.unwrap();
    let api = api_slot.lock().unwrap().clone().unwrap();

    let tenant_a = PrincipalContext {
        tenant_id: "tenant-a".into(),
        user_id: "u-a".into(),
        email: "a@example.com".into(),
        role: "member".into(),
        permissions: std::collections::BTreeSet::new(),
        auth_method: "bearer".into(),
    };
    let tenant_b = PrincipalContext {
        tenant_id: "tenant-b".into(),
        user_id: "u-b".into(),
        email: "b@example.com".into(),
        role: "member".into(),
        permissions: std::collections::BTreeSet::new(),
        auth_method: "bearer".into(),
    };

    // Tenant A spawns "shared-id"; Tenant B can spawn its own "shared-id" and cannot cancel A's.
    let spawn_a = api
        .events_request(
            &tenant_a,
            HOST_TASK,
            json!({
                "op": "spawn",
                "task_id": "shared-id",
                "topic": "demo.work.step",
                "on_cancel_topic": "demo.work.cancel",
                "delay_ms": 5000,
                "payload": { "value": "a" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(spawn_a["spawned"], true);

    let cancel_b_miss = api
        .events_request(
            &tenant_b,
            HOST_TASK,
            json!({ "op": "cancel", "task_id": "shared-id" }),
        )
        .await
        .unwrap();
    assert_eq!(cancel_b_miss["cancelled"], false);

    let spawn_b = api
        .events_request(
            &tenant_b,
            HOST_TASK,
            json!({
                "op": "spawn",
                "task_id": "shared-id",
                "topic": "demo.work.step",
                "delay_ms": 5000,
                "payload": { "value": "b" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(spawn_b["spawned"], true);

    // Rapid cancel + immediate respawn of the same task_id must keep the respawned entry cancellable.
    let cancel_a = api
        .events_request(
            &tenant_a,
            HOST_TASK,
            json!({ "op": "cancel", "task_id": "shared-id" }),
        )
        .await
        .unwrap();
    assert_eq!(cancel_a["cancelled"], true);

    let respawn_a = api
        .events_request(
            &tenant_a,
            HOST_TASK,
            json!({
                "op": "spawn",
                "task_id": "shared-id",
                "topic": "demo.work.step",
                "delay_ms": 5000,
                "payload": { "value": "a2" }
            }),
        )
        .await
        .unwrap();
    assert_eq!(respawn_a["spawned"], true);

    // Let the first task finish its cancellation handler; ABA guard must preserve the second task.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let cancel_a2 = api
        .events_request(
            &tenant_a,
            HOST_TASK,
            json!({ "op": "cancel", "task_id": "shared-id" }),
        )
        .await
        .unwrap();
    assert_eq!(cancel_a2["cancelled"], true);

    let cancel_b = api
        .events_request(
            &tenant_b,
            HOST_TASK,
            json!({ "op": "cancel", "task_id": "shared-id" }),
        )
        .await
        .unwrap();
    assert_eq!(cancel_b["cancelled"], true);
}

#[path = "task_port/request_tests.rs"]
mod request_tests;
