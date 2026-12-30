//! Signed parallel panel shared by desktop restart and revocation tests.
use super::*;
use crate::{agipkg, PluginInstallRequest, PluginTaskStatus};
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::HostKernel;
use serde_json::json;
use std::fs;

pub(super) const ID: &str = "demo.panel";

pub(super) fn manager(root: &Path, profile: &str) -> Arc<PluginManager> {
    PluginManager::new(
        profile,
        root,
        HostKernel::new(profile),
        Arc::new(WasmtimePtcRuntime::new()),
    )
}

pub(super) fn trust_publisher(root: &Path, pm: &PluginManager) {
    let key = root.join("publisher.key");
    agipkg::keygen(&key).unwrap();
    let public = fs::read_to_string(key.with_extension("pub")).unwrap();
    fs::write(
        pm.profile_dir.join("trusted_publishers.json"),
        json!([public.trim()]).to_string(),
    )
    .unwrap();
}

pub(super) async fn install(root: &Path, pm: &Arc<PluginManager>, version: &str) {
    install_panel(root, pm, version, false).await;
}

pub(super) async fn install_panel(
    root: &Path,
    pm: &Arc<PluginManager>,
    version: &str,
    layout: bool,
) {
    let stage = root.join("stage");
    fs::create_dir_all(stage.join("ui")).unwrap();
    fs::write(
        stage.join("ui/main.mjs"),
        format!("export const version = '{version}'"),
    )
    .unwrap();
    let mut spec = json!({
        "schema_version":"2.1", "id":ID, "name":"Panel", "version":version,
        "runtime":{"kind":"declarative", "parallel":true},
        "permissions":{"required":["ui:client_module","ui:slot:header.actions"]},
        "ui":{"slots":[{"slot":"header.actions","id":"panel",
            "title":"Panel", "renderer":"client_module","scope":"session_maybe",
            "entry":"ui/main.mjs","export_name":"Panel","match_key":"test"}]},
        "assets":{"ui_dir":"ui"}
    });
    if layout {
        spec["permissions"]["required"][1] = json!("ui:slot:workspace.rightbar");
        spec["ui"]["slots"][0] = json!({
            "slot":"workspace.rightbar","id":"panel","title":"Layout",
            "renderer":"client_module","scope":"root","entry":"ui/main.mjs",
            "export_name":"Layout"
        });
    }
    fs::write(stage.join("agistack-plugin.json"), spec.to_string()).unwrap();
    let pack = root.join("panel.agipkg");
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
    let done = pm.tasks().wait_for(&job.id, 10_000).await.unwrap();
    assert_eq!(done.status, PluginTaskStatus::Done, "{done:?}");
}

pub(super) async fn acquire(
    pm: &PluginManager,
    owner: &UiLeaseOwner,
    scope: &str,
) -> Result<UiLeaseSnapshot, UiLeaseError> {
    let rev = pm.client_modules(ID).unwrap().revision;
    let entry = format!("/api/v1/plugins/{ID}/assets/ui/main.mjs?rev={rev}");
    pm.acquire_ui_lease(
        owner,
        &PrincipalContext::local_desktop(),
        UiLeaseRequest {
            plugin_id: ID,
            scope,
            entry: &entry,
            expected_lease_id: None,
            session_id: None,
        },
    )
    .await
}
