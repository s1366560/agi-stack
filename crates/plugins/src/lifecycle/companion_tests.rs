use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    HostKernel, PluginManifestV2, PluginNativeCompanionSpec, PluginRuntimeKind,
    PLUGIN_SCHEMA_VERSION_V2_1,
};
use async_trait::async_trait;
use serde_json::json;

use super::{NativeCompanionActivation, NativeCompanionHostHook};
use crate::manager::{PluginManager, PluginRowChange};

#[derive(Debug, Clone, PartialEq, Eq)]
enum HookEvent {
    Activated {
        plugin_id: String,
        generation: u64,
        sha256: String,
        locale: String,
    },
    Disabled(String),
    Uninstalled(String),
}

#[derive(Default)]
struct RecordingCompanionHook {
    events: Mutex<Vec<HookEvent>>,
}

impl RecordingCompanionHook {
    fn events(&self) -> Vec<HookEvent> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl NativeCompanionHostHook for RecordingCompanionHook {
    async fn on_companion_activated(
        &self,
        activation: NativeCompanionActivation,
    ) -> Result<(), String> {
        assert!(
            activation.program.path.exists(),
            "materialized companion binary must exist while Program is alive"
        );
        self.events.lock().unwrap().push(HookEvent::Activated {
            plugin_id: activation.plugin_id,
            generation: activation.generation,
            sha256: activation.program.sha256.clone(),
            locale: activation.locale,
        });
        Ok(())
    }

    async fn on_companion_disabled(&self, plugin_id: &str, patch_revision: Option<u64>) {
        assert!(
            patch_revision.is_some(),
            "disable hook must propagate updated patch_revision for Standby CAS"
        );
        self.events
            .lock()
            .unwrap()
            .push(HookEvent::Disabled(plugin_id.to_owned()));
    }

    async fn on_companion_uninstalled(&self, plugin_id: &str) {
        self.events
            .lock()
            .unwrap()
            .push(HookEvent::Uninstalled(plugin_id.to_owned()));
    }
}

fn pack_signed_companion_agipkg(
    root: &Path,
    key: &Path,
    plugin_id: &str,
    version: &str,
    binary_bytes: &[u8],
) -> (std::path::PathBuf, String) {
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let source = tempfile::tempdir().unwrap();
    let stage = tempfile::tempdir().unwrap();
    let bin_name = if platform.starts_with("windows-") {
        "demo-companion-ui.exe"
    } else {
        "demo-companion-ui"
    };
    let bin_file = source
        .path()
        .join("programs")
        .join(&platform)
        .join(bin_name);
    fs::create_dir_all(bin_file.parent().unwrap()).unwrap();
    fs::write(&bin_file, binary_bytes).unwrap();

    let mut companion = PluginNativeCompanionSpec {
        program: "demo-companion-ui".into(),
        program_variants: BTreeMap::new(),
    };
    crate::program::stage_native_companion(source.path(), stage.path(), &mut companion).unwrap();

    let mut manifest = PluginManifestV2::new(
        plugin_id,
        "Demo Companion Plugin",
        version,
        PluginRuntimeKind::Declarative,
    );
    manifest.schema_version = PLUGIN_SCHEMA_VERSION_V2_1.into();
    manifest.compatibility.platforms = vec!["desktop".into()];
    manifest.runtime.parallel = true;
    manifest.permissions.required = vec!["desktop:surface".into()];
    manifest.permissions.optional = vec!["desktop:capture".into()];
    manifest.settings.schema = Some(json!({
        "type": "object",
        "properties": {
            "locale": { "type": "string" }
        },
        "additionalProperties": false
    }));
    manifest.settings.defaults = json!({ "locale": "en" });
    manifest.ui.native_companion = Some(companion);
    fs::write(
        stage.path().join("agistack-plugin.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let pkg = root.join(format!("{plugin_id}-{version}.agipkg"));
    crate::agipkg::pack(stage.path(), &pkg).unwrap();
    crate::agipkg::sign(&pkg, key).unwrap();
    let expected_sha = crate::agipkg::sha256(binary_bytes);
    (pkg, expected_sha)
}

#[tokio::test]
async fn boot_time_disabled_companion_does_not_spawn_and_lifecycle_hooks_fire_accurately() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("publisher.key");
    crate::agipkg::keygen(&key).unwrap();
    let (pkg_v1, expected_sha) = pack_signed_companion_agipkg(
        tmp.path(),
        &key,
        "demo.native-hud",
        "1.0.0",
        b"companion-v1",
    );

    let kernel1 = HostKernel::new("desktop");
    let pm1 = PluginManager::new(
        "desktop",
        tmp.path(),
        kernel1.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    fs::write(
        pm1.profile_dir.join("trusted_publishers.json"),
        json!([fs::read_to_string(key.with_extension("pub"))
            .unwrap()
            .trim()])
        .to_string(),
    )
    .unwrap();
    let hook1 = Arc::new(RecordingCompanionHook::default());
    pm1.attach_native_companion_hook(Arc::clone(&hook1) as Arc<dyn NativeCompanionHostHook>);

    // 1. Signed parallel .agipkg install invokes on_companion_activated with verified SHA-256.
    let install_job = pm1
        .enqueue_install(crate::PluginInstallRequest {
            spec: pkg_v1.display().to_string(),
            allow_incompatible: false,
            accept_risk: false,
            risk_reason: None,
        })
        .unwrap();
    let done = pm1.tasks().wait_for(&install_job.id, 10_000).await.unwrap();
    assert_eq!(done.status, crate::PluginTaskStatus::Done, "{done:?}");
    let events1 = hook1.events();
    assert_eq!(events1.len(), 1);
    match &events1[0] {
        HookEvent::Activated {
            plugin_id,
            generation,
            sha256,
            ..
        } => {
            assert_eq!(plugin_id, "demo.native-hud");
            assert!(*generation > 0);
            assert_eq!(sha256, &expected_sha);
        }
        other => panic!("expected Activated hook event, got {other:?}"),
    }

    // 2. Disabling active plugin invokes on_companion_disabled (Standby).
    pm1.toggle_plugin("demo.native-hud", false, false)
        .await
        .unwrap();
    assert_eq!(
        hook1.events().last(),
        Some(&HookEvent::Disabled("demo.native-hud".into()))
    );

    // 3. Disabling an already-disabled plugin must NOT spuriously invoke on_companion_disabled.
    let count_before = hook1.events().len();
    pm1.toggle_plugin("demo.native-hud", false, false)
        .await
        .unwrap();
    assert_eq!(hook1.events().len(), count_before);
    kernel1.dispose().await;

    // 4. Fresh boot (new PluginManager) with plugin installed-but-disabled MUST NOT spawn companion!
    let kernel2 = HostKernel::new("desktop");
    let pm2 = PluginManager::new(
        "desktop",
        tmp.path(),
        kernel2.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    let hook2 = Arc::new(RecordingCompanionHook::default());
    pm2.attach_native_companion_hook(Arc::clone(&hook2) as Arc<dyn NativeCompanionHostHook>);
    pm2.bootstrap_installed_plugins().await;
    assert!(
        hook2.events().is_empty(),
        "disabled companion plugin at startup must NOT invoke companion hooks: {:?}",
        hook2.events()
    );

    // 5. Re-enabling activates companion, disabling enters Standby, and uninstalling from Standby
    //    still invokes on_companion_uninstalled.
    pm2.toggle_plugin("demo.native-hud", true, false)
        .await
        .unwrap();
    assert!(matches!(
        hook2.events().last(),
        Some(HookEvent::Activated { plugin_id, sha256, .. })
            if plugin_id == "demo.native-hud" && sha256 == &expected_sha
    ));
    pm2.toggle_plugin("demo.native-hud", false, false)
        .await
        .unwrap();
    assert_eq!(
        hook2.events().last(),
        Some(&HookEvent::Disabled("demo.native-hud".into()))
    );

    let uninstall_job = pm2.enqueue_uninstall("demo.native-hud").unwrap();
    let done = pm2
        .tasks()
        .wait_for(&uninstall_job.id, 10_000)
        .await
        .unwrap();
    assert_eq!(done.status, crate::PluginTaskStatus::Done, "{done:?}");
    assert_eq!(
        hook2.events().last(),
        Some(&HookEvent::Uninstalled("demo.native-hud".into()))
    );

    kernel2.dispose().await;
}

#[tokio::test]
async fn batch_config_and_grant_reload_does_not_flash_companion_into_standby() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("publisher.key");
    crate::agipkg::keygen(&key).unwrap();
    let (pkg_v1, expected_sha) = pack_signed_companion_agipkg(
        tmp.path(),
        &key,
        "demo.native-reload",
        "1.0.0",
        b"companion-reload-v1",
    );

    let kernel = HostKernel::new("desktop");
    let pm = PluginManager::new(
        "desktop",
        tmp.path(),
        kernel.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    fs::write(
        pm.profile_dir.join("trusted_publishers.json"),
        json!([fs::read_to_string(key.with_extension("pub"))
            .unwrap()
            .trim()])
        .to_string(),
    )
    .unwrap();
    let hook = Arc::new(RecordingCompanionHook::default());
    pm.attach_native_companion_hook(Arc::clone(&hook) as Arc<dyn NativeCompanionHostHook>);

    let install_job = pm
        .enqueue_install(crate::PluginInstallRequest {
            spec: pkg_v1.display().to_string(),
            allow_incompatible: false,
            accept_risk: false,
            risk_reason: None,
        })
        .unwrap();
    let done = pm.tasks().wait_for(&install_job.id, 10_000).await.unwrap();
    assert_eq!(done.status, crate::PluginTaskStatus::Done, "{done:?}");
    assert_eq!(hook.events().len(), 1);

    // Apply a batch config + grant edit on the active companion plugin (in both plan.stop and plan.start).
    let rev = pm.patch_revision().unwrap();
    let cfg_rev = pm
        .get_plugin_config_versioned("demo.native-reload")
        .await
        .unwrap()
        .revision;
    let next_rev = pm
        .apply_profile_patch_at_revision(
            vec![PluginRowChange {
                row_id: "demo.native-reload".into(),
                config: Some(json!({ "locale": "zh-CN" })),
                expected_revision: Some(cfg_rev),
                granted_permissions: Some(vec!["desktop:surface".into(), "desktop:capture".into()]),
                ..Default::default()
            }],
            rev,
        )
        .await
        .expect("batch config/grant reload must succeed");
    assert!(next_rev > rev);

    let events = hook.events();
    assert!(
        !events.iter().any(|e| matches!(e, HookEvent::Disabled(_))),
        "batch config/grant reload must NOT spuriously flash companion into Standby: {events:?}"
    );
    assert!(
        matches!(
            events.last(),
            Some(HookEvent::Activated {
                plugin_id,
                sha256,
                locale,
                ..
            }) if plugin_id == "demo.native-reload" && sha256 == &expected_sha && locale == "zh-CN"
        ),
        "batch reload must reactivate companion with updated locale: {events:?}"
    );

    kernel.dispose().await;
}
