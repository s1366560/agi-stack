//! Exercise the production desktop service and HelperCuaProvider against a private stdio fixture.
#![cfg(all(unix, feature = "in-host"))]
use agistack_cua_plugin::{legacy_manifest as manifest, CuaFactory, PLUGIN_ID};
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    scoped_api::service::GuestServiceGate, HostKernel, PluginHttpRequest, PluginManifestV2,
    PrincipalContext, RuntimeResult, ScopedHostApi, ZeroPrivilegePlugin,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

#[path = "../src/policy.rs"]
mod policy;

struct Guest;

#[async_trait]
impl GuestServiceGate for Guest {
    async fn select(&self, _: PrincipalContext, _: &str) -> RuntimeResult<String> {
        Ok("cua".into())
    }
    async fn policy(&self, _: PrincipalContext, op: &str, input: Value) -> RuntimeResult<Value> {
        Ok(policy::dispatch(op, input).expect("expected the public listing policy"))
    }
}

#[async_trait]
impl ZeroPrivilegePlugin for Guest {
    fn manifest(&self) -> PluginManifestV2 {
        manifest()
    }
    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        let helper = host.settings_get()["helper_bin"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            fs::read(helper).unwrap(),
            include_bytes!("catalog_helper.py")
        );
        host.activate_guest_service(Arc::new(Guest)).await
    }
}

async fn mount(dir: &tempfile::TempDir, allow_catalog: bool) -> HostKernel {
    let helper = dir.path().join("fixture");
    fs::write(&helper, include_bytes!("catalog_helper.py")).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let kernel = HostKernel::new("desktop");
    let path = dir.path().join("permissions.json");
    kernel
        .register_guest_adapter(manifest(), move || {
            Arc::new(CuaFactory::new(path, Arc::new(WasmtimePtcRuntime::new())))
        })
        .unwrap();
    let grants = (!allow_catalog).then(|| {
        manifest()
            .permissions
            .required
            .into_iter()
            .filter(|cap| cap != "route:register:/access/catalog")
            .collect()
    });
    kernel
        .mount_plugin(Arc::new(Guest), Some(json!({"helper_bin":helper})), grants)
        .await
        .unwrap();
    kernel
}

async fn call(kernel: &HostKernel, path: &str, query: &str, body: Value) -> (u16, Value) {
    let method = if body.is_null() { "GET" } else { "POST" };
    let Some(route) = kernel.routes().match_route(PLUGIN_ID, method, path) else {
        return (404, Value::Null);
    };
    if path == "/access/catalog" || method == "POST" {
        assert_eq!(
            route.info.permission.as_deref(),
            Some("agistack.cua:manage")
        );
    }
    let response = (route.handler)(PluginHttpRequest {
        method: method.into(),
        plugin_id: PLUGIN_ID.into(),
        relative_path: path.into(),
        full_path: format!("/api/v1/p/{PLUGIN_ID}{path}"),
        path_params: Default::default(),
        query: [("q".to_owned(), query.to_owned())].into_iter().collect(),
        headers: Default::default(),
        body: serde_json::to_vec(&body).unwrap(),
        principal: PrincipalContext::local_desktop(),
        trace_id: "catalog-test".into(),
    })
    .await;
    (
        response.status,
        serde_json::from_slice(response.body_bytes()).unwrap(),
    )
}

#[tokio::test]
async fn synthetic_local_catalog_requires_its_grant_and_rechecks_the_selected_id() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = mount(&dir, true).await;
    let (status, rows) = call(&kernel, "/access/catalog", "editor", Value::Null).await;
    assert_eq!(status, 200, "{rows}");
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["id"], "com.one.Editor");
    assert_eq!(rows[1]["id"], "com.two.Editor");
    assert_eq!(rows[1]["app_name"], "Editor");
    let png = rows[1]["icon_data_url"]
        .as_str()
        .unwrap()
        .strip_prefix("data:image/png;base64,")
        .unwrap();
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, png).unwrap();
    assert_eq!(
        image::guess_format(&bytes).unwrap(),
        image::ImageFormat::Png
    );
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 1);
    assert!(rows[1].get("pid").is_none());
    let before = call(&kernel, "/access/applications", "", Value::Null)
        .await
        .1;
    assert_eq!(before["persistence_available"], true);
    assert_eq!(before["grants"], json!([]));
    // A helper advertising signed identities must prove one even for manual
    // grants. A missing digest must never silently fall back to the bundle ID.
    for from_catalog in [true, false] {
        let missing =
            json!({"id":rows[0]["id"],"decision":"always_view","from_catalog":from_catalog});
        let (status, error) = call(&kernel, "/access/decision", "", missing).await;
        assert_eq!(status, 409, "{error}");
        assert_eq!(error["failure"]["code"], "APP_NOT_AVAILABLE");
    }
    let decision = json!({"id":rows[1]["id"],"decision":"always_allow","from_catalog":true});
    let (status, saved) = call(&kernel, "/access/decision", "", decision.clone()).await;
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["grants"][0]["id"], "com.two.Editor");
    assert_eq!(saved["grants"][0]["app_name"], "Editor");
    let disk: Value =
        serde_json::from_slice(&fs::read(dir.path().join("permissions.json")).unwrap()).unwrap();
    assert!(disk["records"].get("com.two.Editor").is_none());
    assert_eq!(
        disk["scoped_records"]["com.two.Editor"]["attributes"]["cua.identity"][0],
        "a".repeat(64)
    );
    assert!(!saved.to_string().contains(&"a".repeat(64)));
    kernel.dispose().await;
    let limited = mount(&dir, false).await;
    assert_eq!(
        call(&limited, "/access/catalog", "", Value::Null).await.0,
        404
    );
    assert_eq!(
        call(&limited, "/access/decision", "", decision).await.0,
        403
    );
    let persisted = call(&limited, "/access/applications", "", Value::Null)
        .await
        .1;
    assert_eq!(persisted["grants"], saved["grants"]);
    let downgrade = json!({"id":"com.two.Editor","decision":"always_view"});
    let (status, changed) = call(&limited, "/access/decision", "", downgrade).await;
    assert_eq!(status, 200, "{changed}");
    assert_eq!(changed["grants"][0]["decision"], "always_view");
    let manual = json!({"id":"com.one.Editor","decision":"always_deny"});
    assert_eq!(call(&limited, "/access/decision", "", manual).await.0, 200);
    limited.dispose().await;
}
