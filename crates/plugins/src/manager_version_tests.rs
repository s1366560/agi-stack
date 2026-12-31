use super::*;
use crate::manifest::AGISTACK_PLUGIN_API_VERSION;

#[test]
fn resolve_host_product_version_handles_fallback_beta_stable_and_invalid() {
    assert_eq!(
        PluginManager::resolve_host_product_version(None).unwrap(),
        "0.2.0"
    );
    assert_eq!(
        PluginManager::resolve_host_product_version(Some("")).unwrap(),
        "0.2.0"
    );
    assert_eq!(
        PluginManager::resolve_host_product_version(Some("   ")).unwrap(),
        "0.2.0"
    );
    assert_eq!(
        PluginManager::resolve_host_product_version(Some("0.3.0-beta.1")).unwrap(),
        "0.3.0-beta.1"
    );
    assert_eq!(
        PluginManager::resolve_host_product_version(Some(" 0.3.0 ")).unwrap(),
        "0.3.0"
    );
    assert_eq!(
        PluginManager::resolve_host_product_version(Some("0.3.0+build.42")).unwrap(),
        "0.3.0+build.42"
    );
    for bad in [
        "v0.3.0",
        "0.3",
        "01.2.3",
        "0.3.0-beta.01",
        "0.3.0-",
        "0.3.0+",
    ] {
        assert!(
            PluginManager::resolve_host_product_version(Some(bad)).is_err(),
            "expected invalid semver '{bad}' to fail closed"
        );
    }
}

#[test]
fn host_capabilities_snapshot_tracks_immutable_product_version_and_keeps_host_api_0_2_0() {
    let dir = tempfile::tempdir().unwrap();
    let ptc: Arc<dyn WasmJsExecutorPort> = Arc::new(agistack_ptc_wasm::WasmtimePtcRuntime::new());

    let default_pm = PluginManager::new(
        "desktop",
        dir.path(),
        HostKernel::new("desktop"),
        Arc::clone(&ptc),
    );
    assert_eq!(default_pm.host_version(), "0.2.0");
    let default_snap = default_pm.host_capabilities_snapshot();
    assert_eq!(default_snap.host_version, "0.2.0");
    assert_eq!(default_snap.host_api, AGISTACK_PLUGIN_API_VERSION);
    assert_eq!(default_snap.host_api, "0.2.0");
    assert_eq!(default_snap.max_schema_version, "3.0");

    let blank_pm = PluginManager::new_with_host_version(
        "desktop",
        dir.path(),
        HostKernel::new("desktop"),
        Arc::clone(&ptc),
        Some("  "),
    )
    .unwrap();
    assert_eq!(blank_pm.host_version(), "0.2.0");
    assert_eq!(blank_pm.host_capabilities_snapshot().host_version, "0.2.0");

    for version in ["0.3.0-beta.1", "0.3.0"] {
        let pm = PluginManager::new_with_host_version(
            "desktop",
            dir.path(),
            HostKernel::new("desktop"),
            Arc::clone(&ptc),
            Some(version),
        )
        .unwrap();
        assert_eq!(pm.host_version(), version);
        let snap = pm.host_capabilities_snapshot();
        assert_eq!(snap.host_version, version);
        assert_eq!(snap.host_api, "0.2.0");
        assert_eq!(snap.max_schema_version, "3.0");
    }

    assert!(PluginManager::new_with_host_version(
        "desktop",
        dir.path(),
        HostKernel::new("desktop"),
        ptc,
        Some("v0.3.0-beta.1"),
    )
    .is_err());
}
