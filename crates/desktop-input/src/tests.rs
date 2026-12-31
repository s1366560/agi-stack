use super::*;
use agistack_adapters_cua::{
    cua_bridge::wrap_cua_program, CuaAppDescriptor, CuaConsentChoice, MockCuaProvider,
};
use agistack_core::agent::ptc::{PtcQuota, PtcRequest};
use std::collections::BTreeMap;

#[test]
fn absolute_helper_setting_takes_precedence_over_environment_fallback() {
    let dir = std::env::temp_dir();
    let configured = dir.join("configured");
    let fallback = dir.join("fallback");
    assert_eq!(
        helper_path(&json!({"helper_bin": configured}), fallback.to_str()).unwrap(),
        configured.to_str().unwrap()
    );
    assert_eq!(
        helper_path(&json!({"helper_bin": "  "}), fallback.to_str()).unwrap(),
        fallback.to_str().unwrap()
    );
    assert!(helper_path(&json!({"helper_bin":"relative"}), fallback.to_str()).is_err());
    assert!(helper_path(&json!({}), Some("relative")).is_err());
}
#[tokio::test]
async fn cua_run_code_executes_dsh_object_api_inside_quickjs_wasm() {
    let reg = Arc::new(CuaProviderRegistry::new());
    let mock = Arc::new(MockCuaProvider::default());
    reg.register("cua-mock", mock.clone()).unwrap();
    let perms = Arc::new(CuaPermissionStore::in_memory());
    perms
        .record_decision(
            "sess-ptc",
            &CuaAppDescriptor {
                id: "com.demo.Notes".into(),
                app_name: "Notes".into(),
                executable_path: None,
                icon_target: None,
                attributes: BTreeMap::new(),
            },
            CuaConsentChoice::SessionOnly,
        )
        .unwrap();
    let engine = Arc::new(DshCuaEngine::new(reg, perms, ""));
    let ptc = WasmtimePtcRuntime::new();

    let code = r#"
        const app = await cua.getApp("com.demo.Notes");
        const wins = await app.getWindows();
        const win = await app.getWindow(wins[0].windowId);
        const tree = await win.getAccessibilityTree({ maxDepth: 4 });
        const clickRes = await win.click("el-1");
        const shot = await win.getScreenshot();
        inspect("tree", tree, shot);
        return { windowId: win.windowId, clicked: clickRes.dispatched };
    "#;

    let req = PtcRequest {
        program_id: "test-cua-ptc".into(),
        source: wrap_cua_program(code),
        input: Value::Null,
        allowed_tools: vec![TOOL_CUA.to_string()],
        quota: PtcQuota::default(),
    };
    let invoker = Arc::new(EnginePtcInvoker {
        listing: Listing::Provider,
        engine: Arc::clone(&engine),
        session_id: "sess-ptc".into(),
        effects: CuaEffects::default(),
        last_rejection: Default::default(),
    });
    let outcome = ptc.execute_with_arc_invoker(&req, invoker).await.unwrap();

    assert_eq!(outcome.output["result"]["windowId"], json!("win-1"));
    assert_eq!(outcome.output["result"]["clicked"], json!(true));
    let inspected = outcome.output["inspected"].as_array().unwrap();
    assert_eq!(inspected.len(), 3);
    assert_eq!(inspected[0], json!("tree"));
    assert!(inspected[1].as_str().unwrap().contains("Button \"Submit\""));
    assert_eq!(inspected[2]["width"], json!(1280));
    assert!(mock.dispatched_methods().contains(&"click".to_string()));
    assert!(mock
        .dispatched_methods()
        .contains(&"screenshot".to_string()));
}
