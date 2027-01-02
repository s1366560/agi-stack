use super::*;
use crate::task_dispatcher::TaskDispatcher;
use agistack_cloud_edge_contracts::{DispatchTaskRequest, DispatchedTaskStatus};
use agistack_plugin_sdk::native::{journal::ScopedJournal, PluginManifestV2, ZeroPrivilegePlugin};
use agistack_runtime::HostKernel;
use async_trait::async_trait;

#[derive(Default)]
struct Capture(std::sync::OnceLock<ScopedHostApi>);

#[async_trait]
impl ZeroPrivilegePlugin for Capture {
    fn manifest(&self) -> PluginManifestV2 {
        crate::manifest()
    }
    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        self.0.get_or_init(|| host.clone());
        Ok(())
    }
}

async fn registry() -> (HostKernel, SharedDeviceRegistry, PrincipalContext) {
    let kernel = HostKernel::new("desktop");
    let probe = Arc::new(Capture::default());
    kernel
        .mount_plugin(probe.clone(), None, None)
        .await
        .unwrap();
    let devices = Arc::new(DeviceRegistry::new(probe.0.get().unwrap().clone()));
    (kernel, devices, PrincipalContext::local_desktop())
}

async fn register(
    devices: &DeviceRegistry,
    owner: &PrincipalContext,
    id: &str,
) -> mpsc::Receiver<DeviceTunnelFrame> {
    let (tx, rx) = mpsc::channel(1);
    devices
        .register_tunnel_device(
            owner,
            TunnelDeviceInfo {
                device_id: id.into(),
                device_name: id.into(),
                kind: DeviceKind::Desktop,
                platform: "os".into(),
                arch: "test".into(),
                app_version: "test".into(),
                capabilities: vec!["local_agent".into()],
                workspaces: vec![],
                execution_model: Some(test_model("at-registration")),
            },
            "connection".into(),
            tx,
        )
        .await
        .unwrap();
    rx
}

#[tokio::test]
async fn expiry_drops_idle_tunnels_and_preserves_only_offline_metadata() {
    let (kernel, devices, owner) = registry().await;
    let rx = register(&devices, &owner, "mac").await;
    let browser = DevicePresenceRequest {
        device_id: "web-window".into(),
        ..Default::default()
    };
    let initial = devices
        .record_web_presence(&owner, browser.clone())
        .await
        .unwrap();
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 2, None));
    assert!(!devices.record_heartbeat(&owner, "mac", "old", 0, None));
    let live = devices.list_for_principal(&owner).await.unwrap();
    assert_eq!(live[0].status, DeviceStatus::Busy);
    assert_eq!(live[0].active_tasks, 2);
    for item in devices.devices.write().unwrap().values_mut() {
        item.dto.last_seen_at_ms = 0;
    }
    let refresh = devices.record_web_presence(&owner, browser).await.unwrap();
    assert_eq!(refresh.connected_at_ms, initial.connected_at_ms);
    assert_eq!(devices.reap_stale(45).await, 1);
    assert!(rx.is_closed());
    assert!(!devices.record_heartbeat(&owner, "mac", "connection", 2, None));
    let list = devices.list_for_principal(&owner).await.unwrap();
    assert_eq!(list[0].status, DeviceStatus::Offline);
    assert_eq!(list[0].active_tasks, 0);
    assert_eq!(list[1].status, DeviceStatus::Online);
    assert!(devices.forget_device(&owner, "mac").await.unwrap());
    assert_eq!(devices.list_for_principal(&owner).await.unwrap().len(), 1);
    kernel.dispose().await;
}

#[tokio::test]
async fn browser_presence_follows_shared_heartbeats_and_forget_across_registries() {
    let (kernel, a, owner) = registry().await;
    let b = DeviceRegistry::new(a.host.clone());
    let browser = DevicePresenceRequest {
        device_id: "web-window".into(),
        ..Default::default()
    };
    let id = browser.device_id.clone();
    let mut initial = a
        .record_web_presence(&owner, browser.clone())
        .await
        .unwrap();
    assert_eq!(
        b.list_for_principal(&owner).await.unwrap(),
        vec![initial.clone()]
    );
    initial.last_seen_at_ms = 1;
    let key = DeviceKey::new(&owner.tenant_id, &owner.user_id, &id);
    a.host
        .storage_set(&owner.tenant_id, &key.storage_key(), json!(initial))
        .await
        .unwrap();
    assert_eq!(
        a.list_for_principal(&owner).await.unwrap()[0].status,
        DeviceStatus::Offline
    );
    let fresh = b.record_web_presence(&owner, browser).await.unwrap();
    a.backdate_last_seen_for_test(&owner, &id, 1);
    assert_eq!(a.reap_stale(45).await, 1);
    assert_eq!(a.list_for_principal(&owner).await.unwrap(), vec![fresh]);
    assert!(a.forget_device(&owner, &id).await.unwrap());
    assert!(b.list_for_principal(&owner).await.unwrap().is_empty());
    b.backdate_last_seen_for_test(&owner, &id, 1);
    assert_eq!(b.reap_stale(45).await, 1);
    assert!(a.list_for_principal(&owner).await.unwrap().is_empty());
    kernel.dispose().await;
}

#[tokio::test]
async fn saturated_tunnel_does_not_leave_an_unsent_task_pending_forever() {
    let (kernel, devices, owner) = registry().await;
    let mut rx = register(&devices, &owner, "mac").await;
    let tasks = TaskDispatcher::new(devices.host.clone(), devices.clone());
    let store = agistack_storage_sqlite::SqliteStore::open_in_memory().unwrap();
    let journal = ScopedJournal::owned(crate::CLOUD_EDGE_PLUGIN_ID, Arc::new(store.journal()));
    let req = |prompt: &str| DispatchTaskRequest {
        device_id: "mac".into(),
        prompt: prompt.into(),
        ..Default::default()
    };
    let first = tasks
        .dispatch_task(&owner, &journal, req("first"))
        .await
        .unwrap();
    let blocked = tasks
        .dispatch_task(&owner, &journal, req("second"))
        .await
        .unwrap();
    assert_eq!(blocked.status, DispatchedTaskStatus::Failed);
    assert_eq!(blocked.error.as_deref(), Some("DEVICE_NOT_ENQUEUED"));
    assert!(
        matches!(rx.try_recv(), Ok(DeviceTunnelFrame::TaskDispatch{task_id,..}) if task_id==first.task_id)
    );
    let replay = tasks
        .dispatch_task(&owner, &journal, req("second"))
        .await
        .unwrap();
    assert_eq!(replay, blocked);
    assert!(rx.try_recv().is_err());
    tasks
        .query_pending(&owner, &journal, "mac", "connection", 0)
        .await
        .unwrap();
    assert!(
        matches!(rx.try_recv(),Ok(DeviceTunnelFrame::TaskReceiptQuery{task_id}) if task_id==first.task_id)
    );
    kernel.dispose().await;
}

#[tokio::test]
async fn historical_device_holds_are_terminal_without_replaying_or_hiding_approvals() {
    use agistack_plugin_sdk::native::journal::{JournalBatch, JournalQuery};

    for code in ["LOOP_PAUSED", "SUPERVISOR_UNAVAILABLE", "AWAITING_HUMAN"] {
        let (kernel, devices, owner) = registry().await;
        let mut rx = register(&devices, &owner, "mac").await;
        let tasks = TaskDispatcher::new(devices.host.clone(), devices.clone());
        let store = agistack_storage_sqlite::SqliteStore::open_in_memory().unwrap();
        let journal = ScopedJournal::owned(crate::CLOUD_EDGE_PLUGIN_ID, Arc::new(store.journal()));
        let req = DispatchTaskRequest {
            device_id: "mac".into(),
            prompt: "probe".into(),
            ..Default::default()
        };
        let mut task = tasks
            .dispatch_task(&owner, &journal, req.clone())
            .await
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(DeviceTunnelFrame::TaskDispatch { .. })
        ));

        // Recreate a pre-upgrade head while retaining its original pending index.
        let (revision, body) = journal
            .load(&owner.tenant_id, &owner.user_id)
            .await
            .unwrap()
            .unwrap();
        let mut head = journal
            .page(
                &owner.tenant_id,
                &owner.user_id,
                JournalQuery {
                    category: "edge.task.v1".into(),
                    channel: task.task_id.clone(),
                    through: i64::MAX,
                    reverse: true,
                    limit: 1,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        let mut saved: serde_json::Value = serde_json::from_str(&head.body).unwrap();
        task.status = DispatchedTaskStatus::WaitingIntervention;
        task.remote_session_id = Some("session".into());
        task.error = Some(code.into());
        saved["task"] = serde_json::json!(task);
        head.seq = revision + 1;
        head.body = saved.to_string();
        assert!(journal
            .compare_and_append(
                &owner.tenant_id,
                &owner.user_id,
                JournalBatch {
                    expected_revision: revision,
                    body,
                    append: vec![head],
                    ..Default::default()
                }
            )
            .await
            .unwrap());

        let waiting = code == "AWAITING_HUMAN";
        let current = tasks
            .get_task(&owner, &journal, &task.task_id)
            .await
            .unwrap()
            .unwrap();
        if waiting {
            assert_eq!(current, task);
        } else {
            assert_eq!(current.status, DispatchedTaskStatus::Failed);
            assert_eq!(current.error.as_deref(), Some("AGENT_FAILED"));
            assert!(current.final_text.is_none());
        }
        assert_eq!(
            tasks.list_tasks(&owner, &journal).await.unwrap(),
            vec![current.clone()]
        );
        assert_eq!(
            tasks
                .dispatch_task(&owner, &journal, req.clone())
                .await
                .unwrap(),
            current
        );
        assert!(rx.try_recv().is_err());
        let repeated = DeviceTunnelFrame::TaskPaused {
            task_id: task.task_id.clone(),
            remote_session_id: "session".into(),
            code: code.into(),
        };
        tasks
            .apply_frame(&owner, &journal, "mac", "connection", &repeated)
            .await
            .unwrap();
        tasks
            .query_pending(&owner, &journal, "mac", "connection", 0)
            .await
            .unwrap();
        if waiting {
            assert!(
                matches!(rx.try_recv(),Ok(DeviceTunnelFrame::TaskReceiptQuery { task_id }) if task_id == task.task_id)
            );
        } else {
            // A late completion or cancellation cannot reopen a retired operation.
            let completed = DeviceTunnelFrame::TaskCompleted {
                task_id: task.task_id.clone(),
                final_text: "late".into(),
            };
            tasks
                .apply_frame(&owner, &journal, "mac", "connection", &completed)
                .await
                .unwrap();
            assert_eq!(
                tasks
                    .cancel_task(&owner, &journal, &task.task_id)
                    .await
                    .unwrap(),
                current
            );
        }
        assert!(rx.try_recv().is_err());

        // The original KV store remains a replay barrier even with no journal head.
        let key = format!("tasks/{}/{}", owner.user_id, task.task_id);
        devices
            .host
            .storage_set(&owner.tenant_id, &key, saved["task"].clone())
            .await
            .unwrap();
        devices
            .host
            .storage_set(
                &owner.tenant_id,
                &format!("{key}/request"),
                saved["fingerprint"].clone(),
            )
            .await
            .unwrap();
        let old = agistack_storage_sqlite::SqliteStore::open_in_memory().unwrap();
        let old_journal =
            ScopedJournal::owned(crate::CLOUD_EDGE_PLUGIN_ID, Arc::new(old.journal()));
        assert_eq!(
            tasks
                .dispatch_task(&owner, &old_journal, req)
                .await
                .unwrap(),
            current
        );
        assert!(rx.try_recv().is_err());
        kernel.dispose().await;
    }
}

#[tokio::test]
async fn unconfirmed_receipt_clears_only_after_matching_device_acknowledges_again() {
    let (kernel, devices, owner) = registry().await;
    let _rx = register(&devices, &owner, "mac").await;
    let tasks = TaskDispatcher::new(devices.host.clone(), devices);
    let store = agistack_storage_sqlite::SqliteStore::open_in_memory().unwrap();
    let journal = ScopedJournal::owned(crate::CLOUD_EDGE_PLUGIN_ID, Arc::new(store.journal()));
    let req = DispatchTaskRequest {
        device_id: "mac".into(),
        prompt: "probe".into(),
        ..Default::default()
    };
    let task = tasks.dispatch_task(&owner, &journal, req).await.unwrap();
    let ack = |sid: &str| DeviceTunnelFrame::TaskAck {
        task_id: task.task_id.clone(),
        remote_session_id: sid.into(),
    };
    let unconfirmed = DeviceTunnelFrame::TaskFailed {
        task_id: task.task_id.clone(),
        error: "AGENT_COMPLETION_UNCONFIRMED".into(),
    };
    for frame in [ack("actual"), unconfirmed, ack("different")] {
        tasks
            .apply_frame(&owner, &journal, "mac", "connection", &frame)
            .await
            .unwrap();
    }
    let pending = tasks
        .get_task(&owner, &journal, &task.task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.error.as_deref(),
        Some("AGENT_COMPLETION_UNCONFIRMED")
    );
    tasks
        .apply_frame(&owner, &journal, "mac", "connection", &ack("actual"))
        .await
        .unwrap();
    let confirmed = tasks
        .get_task(&owner, &journal, &task.task_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(confirmed.error, None);
    assert_eq!(confirmed.status, DispatchedTaskStatus::Running);
    kernel.dispose().await;
}

#[tokio::test]
async fn ordinary_tasks_do_not_authorize_an_unverified_approval() {
    let (kernel, devices, owner) = registry().await;
    let mut rx = register(&devices, &owner, "mac").await;
    let tasks = TaskDispatcher::new(devices.host.clone(), devices);
    let store = agistack_storage_sqlite::SqliteStore::open_in_memory().unwrap();
    let journal = ScopedJournal::owned(crate::CLOUD_EDGE_PLUGIN_ID, Arc::new(store.journal()));
    let req = DispatchTaskRequest {
        device_id: "mac".into(),
        prompt: "check".into(),
        ..Default::default()
    };
    let task = tasks.dispatch_task(&owner, &journal, req).await.unwrap();
    assert!(matches!(
        rx.try_recv(),
        Ok(DeviceTunnelFrame::TaskDispatch { .. })
    ));
    assert!(tasks
        .resolve_approval(
            &owner,
            &journal,
            &task.task_id,
            "unguarded".into(),
            "approve_once".into()
        )
        .await
        .is_err());
    assert!(rx.try_recv().is_err());
    kernel.dispose().await;
}

#[tokio::test]
async fn dropped_frames_counter_tracks_local_and_relayed_backpressure_drops() {
    let (kernel, devices, owner) = registry().await;
    // `register` allocates an mpsc channel of capacity 1.
    let _rx = register(&devices, &owner, "mac").await;
    assert_eq!(devices.dropped_frames(), 0);

    // Fill the single buffer slot.
    devices
        .send_to_device(
            &owner,
            "mac",
            None,
            DeviceTunnelFrame::TaskCancel {
                task_id: "t-fill".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(devices.dropped_frames(), 0);

    // Second local send hits channel_full -> error + dropped_frames incremented to 1.
    let err = devices
        .send_to_device(
            &owner,
            "mac",
            None,
            DeviceTunnelFrame::TaskCancel {
                task_id: "t-drop-local".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unavailable"));
    assert_eq!(devices.dropped_frames(), 1);

    // Relayed frame onto the full tunnel returns false + increments dropped_frames to 2.
    let delivered = devices.deliver_relayed_frame(
        "replica-local",
        RelayedTunnelFrame {
            origin_replica_id: "replica-peer".into(),
            tenant_id: owner.tenant_id.clone(),
            user_id: owner.user_id.clone(),
            target_device_id: "mac".into(),
            frame: DeviceTunnelFrame::TaskCancel {
                task_id: "t-drop-relayed".into(),
            },
        },
    );
    assert!(!delivered);
    assert_eq!(devices.dropped_frames(), 2);

    kernel.dispose().await;
}

fn test_model(name: &str) -> ExecutionModelDto {
    ExecutionModelDto {
        provider: "ollama".into(),
        model: name.into(),
        llm_intelligence: true,
        context_limit: Some(8192),
    }
}

#[test]
fn legacy_or_malformed_heartbeats_omit_execution_model_and_keep_presence() {
    let frame = json!({"type":"heartbeat","device_id":"mac","active_tasks":0,"ts_ms":1});
    let mut variants = vec![frame.clone()];
    for invalid in [
        json!({"base_url":"https://example.invalid"}),
        json!({"model":"\tforged"}),
        json!({"model":"x".repeat(257)}),
        json!({"model":"https://example.invalid"}),
        json!({"provider":" "}),
        json!({"provider":"x".repeat(65)}),
        json!({"context_limit":0}),
    ] {
        let mut value = frame.clone();
        let mut model = json!(test_model("qwen2.5:1.5b"));
        model
            .as_object_mut()
            .unwrap()
            .extend(invalid.as_object().unwrap().clone());
        value["execution_model"] = model;
        variants.push(value);
    }
    for input in variants {
        let parsed = serde_json::from_value::<DeviceTunnelFrame>(input).unwrap();
        assert_eq!(json!(parsed), frame);
    }
}

#[tokio::test]
async fn model_snapshot_follows_the_current_tunnel_only() {
    let (kernel, devices, owner) = registry().await;
    let old = register(&devices, &owner, "mac").await;
    let read = || devices.execution_model(&owner, None, "mac");
    assert_eq!(read().await.unwrap().unwrap().model, "at-registration");
    let key = DeviceKey::new(&owner.tenant_id, &owner.user_id, "mac");
    let history = devices
        .host
        .storage_get(&owner.tenant_id, &key.storage_key())
        .await
        .unwrap()
        .unwrap();
    assert!(history.get("execution_model").is_none());
    let model = test_model("qwen2.5:1.5b");
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 0, Some(model.clone())));
    assert!(!devices.record_heartbeat(&owner, "mac", "old", 1, Some(test_model("obsolete"))));
    let active = read().await.unwrap().unwrap();
    assert_eq!(active.model, model.model);
    assert_eq!(active.context_limit, model.context_limit);
    assert!(active.llm_intelligence);
    for other in [
        PrincipalContext {
            user_id: "another".into(),
            ..owner.clone()
        },
        PrincipalContext {
            tenant_id: "different".into(),
            ..owner.clone()
        },
    ] {
        assert!(devices
            .execution_model(&other, None, "mac")
            .await
            .unwrap()
            .is_none());
    }
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 1, Some(test_model("changed"))));
    assert_eq!(read().await.unwrap().unwrap().model, "changed");
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 0, None));
    assert!(read().await.unwrap().is_none());
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 0, Some(model)));
    devices.backdate_last_seen_for_test(&owner, "mac", 0);
    assert!(read().await.unwrap().is_none());
    assert!(devices.list_for_principal(&owner).await.unwrap()[0]
        .execution_model
        .is_none());
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 0, Some(test_model("new"))));
    drop(old);
    assert!(read().await.unwrap().is_none());
    devices.disconnect_tunnel(&owner, "mac", "connection").await;
    assert!(devices.list_for_principal(&owner).await.unwrap()[0]
        .execution_model
        .is_none());
    kernel.dispose().await;
}

#[tokio::test]
async fn peer_reads_only_a_live_model_lease_and_cannot_renew_a_replaced_connection() {
    use super::shared::PresenceChange;
    let (kernel, devices, owner) = registry().await;
    let store = agistack_storage_sqlite::SqliteStore::open_in_memory().unwrap();
    let journal = ScopedJournal::owned(crate::CLOUD_EDGE_PLUGIN_ID, Arc::new(store.journal()));
    let mut peer = DeviceRegistry::new(devices.host.clone());
    peer.shared = true;
    let _rx = register(&devices, &owner, "mac").await;
    let sync = |change| devices.sync_tunnel(&owner, &journal, "mac", "connection", change);
    let read = || peer.execution_model(&owner, Some(&journal), "mac");
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 0, Some(test_model("old"))));
    sync(PresenceChange::Connect).await.unwrap();
    assert_eq!(read().await.unwrap().unwrap().model, "old");
    assert!(devices.record_heartbeat(&owner, "mac", "connection", 0, Some(test_model("new"))));
    sync(PresenceChange::Renew).await.unwrap();
    assert_eq!(read().await.unwrap().unwrap().model, "new");
    assert!(devices
        .sync_tunnel(&owner, &journal, "mac", "stale", PresenceChange::Renew)
        .await
        .is_err());
    assert!(peer.execution_model(&owner, None, "mac").await.is_err());
    sync(PresenceChange::Disconnect).await.unwrap();
    assert!(read().await.unwrap().is_none());
    assert!(sync(PresenceChange::Renew).await.is_err());
    kernel.dispose().await;
}
