use super::*;
use crate::{agipkg, PluginInstallRequest, PluginTaskStatus};
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::HostKernel;
use serde_json::json;
use std::fs;

const PANEL_ID: &str = "demo.autoreclaim.panel";

async fn setup_signed_manager(root: &Path) -> Arc<PluginManager> {
    let pm = PluginManager::new(
        "cloud",
        root,
        HostKernel::new("cloud"),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    let key = root.join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let public = fs::read_to_string(key.with_extension("pub")).unwrap();
    pm.add_trusted_publisher(public.trim(), Some("test-pub".into()))
        .unwrap();
    pm
}

async fn install_panel_version(
    root: &Path,
    pm: &Arc<PluginManager>,
    version: &str,
) -> crate::PluginTaskSnapshot {
    let stage = root.join(format!("stage-{version}"));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(stage.join("ui")).unwrap();
    fs::write(
        stage.join("ui/main.mjs"),
        format!("export const version = '{version}';\n"),
    )
    .unwrap();
    let spec = json!({
        "schema_version": "2.1",
        "id": PANEL_ID,
        "name": "Auto Reclaim Panel",
        "version": version,
        "runtime": { "kind": "declarative", "parallel": true },
        "permissions": { "required": ["ui:client_module", "ui:slot:header.actions"] },
        "ui": {
            "isolation": "sandbox",
            "slots": [{
                "slot": "header.actions",
                "id": "panel",
                "title": "Panel",
                "renderer": "client_module",
                "scope": "session_maybe",
                "entry": "ui/main.mjs",
                "export_name": "Panel",
                "match_key": "auto-reclaim-test"
            }]
        },
        "assets": { "ui_dir": "ui" }
    });
    fs::write(stage.join("agistack-plugin.json"), spec.to_string()).unwrap();
    let pack = root.join(format!("panel-{version}.agipkg"));
    agipkg::pack(&stage, &pack).unwrap();
    agipkg::sign(&pack, &root.join("publisher.key")).unwrap();
    let job = pm
        .enqueue_install(PluginInstallRequest {
            spec: pack.display().to_string(),
            allow_incompatible: false,
            accept_risk: false,
            risk_reason: None,
        })
        .unwrap();
    pm.tasks().wait_for(&job.id, 15_000).await.unwrap()
}

async fn acquire_panel_lease(
    pm: &PluginManager,
    owner: &UiLeaseOwner,
    scope: &str,
) -> UiLeaseSnapshot {
    let rev = pm.client_modules(PANEL_ID).unwrap().revision;
    let entry = format!("/api/v1/plugins/{PANEL_ID}/assets/ui/main.mjs?rev={rev}");
    pm.acquire_ui_lease(
        owner,
        &PrincipalContext::local_desktop(),
        UiLeaseRequest {
            plugin_id: PANEL_ID,
            scope,
            entry: &entry,
            expected_lease_id: None,
            session_id: None,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn auto_reclaim_clears_idle_non_session_evicted_lease_without_deadlock() {
    let root = tempfile::tempdir().unwrap();
    let pm = setup_signed_manager(root.path()).await;
    assert_eq!(
        install_panel_version(root.path(), &pm, "1.0.0")
            .await
            .status,
        PluginTaskStatus::Done
    );

    let owner = UiLeaseOwner::new("proj", &PrincipalContext::local_desktop(), "sess-idle");
    let lease_v1 = acquire_panel_lease(&pm, &owner, "tab-idle").await;

    // Move v1 to previous slot via v2 upgrade.
    assert_eq!(
        install_panel_version(root.path(), &pm, "2.0.0")
            .await
            .status,
        PluginTaskStatus::Done
    );

    // Backdate last_active_at_ms beyond the default 5-minute threshold (10 minutes ago).
    {
        let _guard = pm.lock_lease_profile().await.unwrap();
        let mut rows = pm.ui_leases.read_raw_synced().unwrap();
        let row = rows.get_mut(&lease_v1.lease_id).unwrap();
        row.last_active_at_ms = row.last_active_at_ms.saturating_sub(10 * 60 * 1000);
        pm.ui_leases.save(&rows).unwrap();
    }

    // V3 must auto-reclaim the stale non-session v1 lease inside install_parallel without deadlocking.
    let v3 = install_panel_version(root.path(), &pm, "3.0.0").await;
    assert_eq!(v3.status, PluginTaskStatus::Done, "{v3:?}");

    // Audit log records the automatic reclamation.
    let logs = pm.logs().query(&crate::PluginLogQuery::default());
    assert!(
        logs.iter()
            .any(|entry| entry.category == "ui_leases" && entry.message.contains("Auto-reclaimed")),
        "expected auto-reclaim audit log entry"
    );
}

#[tokio::test]
async fn auto_reclaim_preserves_fresh_active_and_session_bound_leases() {
    let root = tempfile::tempdir().unwrap();
    let pm = setup_signed_manager(root.path()).await;
    assert_eq!(
        install_panel_version(root.path(), &pm, "1.0.0")
            .await
            .status,
        PluginTaskStatus::Done
    );

    let owner = UiLeaseOwner::new("proj", &PrincipalContext::local_desktop(), "sess-fresh");
    let lease_v1 = acquire_panel_lease(&pm, &owner, "tab-fresh").await;

    assert_eq!(
        install_panel_version(root.path(), &pm, "2.0.0")
            .await
            .status,
        PluginTaskStatus::Done
    );

    // Fresh non-session lease (idle < 5 min) must still fail closed with parallel_slots_busy.
    let busy_fresh = install_panel_version(root.path(), &pm, "3.0.0").await;
    assert_eq!(busy_fresh.status, PluginTaskStatus::Failed);
    assert!(
        busy_fresh
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("parallel_slots_busy"),
        "{busy_fresh:?}"
    );

    // Backdate last_active_at_ms to 10 minutes ago, but mark the lease as session-bound:
    // auto-reclaim must NEVER evict session-bound leases.
    {
        let _guard = pm.lock_lease_profile().await.unwrap();
        let mut rows = pm.ui_leases.read_raw_synced().unwrap();
        let row = rows.get_mut(&lease_v1.lease_id).unwrap();
        row.last_active_at_ms = row.last_active_at_ms.saturating_sub(10 * 60 * 1000);
        row.session = Some(session::DocumentScope {
            id: "sess-bound".into(),
            incarnation: "inc-1".into(),
        });
        pm.ui_leases.save(&rows).unwrap();
    }

    let busy_session = install_panel_version(root.path(), &pm, "3.0.0").await;
    assert_eq!(busy_session.status, PluginTaskStatus::Failed);
    assert!(
        busy_session
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("parallel_slots_busy"),
        "{busy_session:?}"
    );

    // Once expired, even a session-bound lease is reclaimed automatically.
    {
        let _guard = pm.lock_lease_profile().await.unwrap();
        let mut rows = pm.ui_leases.read_raw_synced().unwrap();
        let row = rows.get_mut(&lease_v1.lease_id).unwrap();
        row.expires_at_ms = 1;
        pm.ui_leases.save(&rows).unwrap();
    }
    let unblocked = install_panel_version(root.path(), &pm, "3.0.0").await;
    assert_eq!(unblocked.status, PluginTaskStatus::Done, "{unblocked:?}");
}
