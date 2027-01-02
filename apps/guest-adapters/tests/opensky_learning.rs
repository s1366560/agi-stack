//! The signed delivery suite passes both publisher-verified archives. Run the
//! normal guest, private resource port, guard, KV routes and replay driver.
//! Never connect to a real desktop or expose a recording route for tests.
use agistack_desktop_assistant_resources::{register, PLUGIN_ID};
use agistack_desktop_control::{
    ConsentTokenRegistry, ControlBounds, DesktopControlNode, DesktopControlPort,
    DesktopHardwareArbiter, FakeDesktopAction, FakeDesktopDriver, FakeSurfaceBridge,
};
use agistack_ptc_wasm::WasmModuleHost;
use agistack_runtime::{
    EventEnvelope, HostKernel, InMemoryScopedStorage, PluginHttpRequest, PluginManifestV2,
    PrincipalContext,
};
use serde_json::{json, Value};
use std::{process::Command, sync::Arc};

struct Desktop {
    kernel: HostKernel,
    driver: Arc<FakeDesktopDriver>,
}

impl Desktop {
    async fn mount(source: &str) -> Self {
        let archive = std::env::var_os(source).expect("missing verified OpenSky archive");
        let read = |file: &str| {
            let output = Command::new("tar")
                .arg("-xzOf")
                .arg(&archive)
                .arg(file)
                .output()
                .unwrap();
            assert!(output.status.success());
            output.stdout
        };
        let manifest: PluginManifestV2 =
            serde_json::from_slice(&read("agistack-plugin.json")).unwrap();
        assert_eq!(manifest.id, PLUGIN_ID);
        let wasm = read("backend/plugin.wasm");
        let grants = manifest.permissions.required.clone();
        let guest = WasmModuleHost::compile(&wasm, manifest).unwrap();
        let kernel = HostKernel::new("desktop");
        let bridge = Arc::new(FakeSurfaceBridge::new());
        bridge.set_handler(Arc::new(|method, _, _| {
            if method == "consent.request" {
                return Ok(json!({"approved":true}));
            }
            Ok(json!({"ok":true}))
        }));
        let driver = Arc::new(FakeDesktopDriver::new());
        kernel.attach_storage_port(Arc::new(InMemoryScopedStorage::new()));
        kernel.attach_desktop_port(Arc::new(DesktopControlPort::new(
            Arc::new(DesktopHardwareArbiter::new()),
            Arc::new(ConsentTokenRegistry::new()),
            driver.clone(),
            bridge,
        )));
        register(&kernel, None).unwrap();
        kernel
            .mount_plugin(Arc::new(guest), None, Some(grants))
            .await
            .unwrap();
        Self { kernel, driver }
    }

    async fn route(&self, method: &str, path: &str, body: Value, status: u16) -> Value {
        let matched = self
            .kernel
            .routes()
            .match_route(PLUGIN_ID, method, path)
            .unwrap();
        let response = (matched.handler)(PluginHttpRequest {
            method: method.into(),
            plugin_id: PLUGIN_ID.into(),
            relative_path: path.into(),
            full_path: format!("/api/v1/p/{PLUGIN_ID}{path}"),
            path_params: matched.path_params,
            query: Default::default(),
            headers: Default::default(),
            body: serde_json::to_vec(&body).unwrap(),
            principal: PrincipalContext::local_desktop(),
            trace_id: "lesson".into(),
        })
        .await;
        let value: Value = serde_json::from_slice(response.body_bytes()).unwrap();
        assert_eq!(response.status, status, "{method} {path}: {value}");
        value
    }

    async fn record(&self, name: &str, action: Value, expected: &str, failed: bool) -> Value {
        let started = self
            .route("POST", "/learning/start", json!({"name":name}), 200)
            .await;
        self.kernel
            .events()
            .request(EventEnvelope::new(
                "tools.invoke.desktop",
                "agistack.agent-runtime",
                &PrincipalContext::local_desktop(),
                json!({"session_id":"recorded","arguments":{"actions":[action,
                {"action":"wait","duration_ms":1,"effect":"none"}]}}),
            ))
            .await
            .unwrap();
        let reviewed = self.route("POST", "/learning/review", json!({}), 200).await;
        assert_ne!(started["revision"], reviewed["revision"]);
        assert_eq!(reviewed["steps"], json!([expected, "wait 1"]));
        assert_eq!(reviewed["failed"], failed);
        let request = json!({"expected_revision":reviewed["revision"]});
        let saved = self
            .route(
                "POST",
                "/learning/save",
                request.clone(),
                if failed { 400 } else { 200 },
            )
            .await;
        let url = format!("/workflows/{name}");
        if failed {
            assert_eq!(saved["error"], "INVALID_WORKFLOW");
            self.route("GET", &url, json!({}), 404).await;
            let retained = self.route("POST", "/learning/review", json!({}), 200).await;
            assert_eq!(retained["revision"], reviewed["revision"]);
            assert_eq!(retained["steps"], reviewed["steps"]);
            self.route("POST", "/learning/cancel", request, 200).await;
        } else {
            assert_eq!(self.route("GET", &url, json!({}), 200).await, saved);
            let replay = self
                .route("POST", &format!("{url}/run"), json!({}), 200)
                .await;
            assert_eq!(replay["status"], "completed");
            assert_eq!(replay["steps_executed"], 2);
        }
        saved
    }
}

fn button(id: &str, name: String, x: f64) -> DesktopControlNode {
    DesktopControlNode {
        id: id.into(),
        name,
        role: "button".into(),
        value: None,
        enabled: true,
        focused: false,
        is_password: false,
        actions: vec!["press".into()],
        bounds: ControlBounds {
            x,
            y: 520.,
            width: 40.,
            height: 40.,
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs with both verified OpenSky archives in the signed delivery matrix"]
async fn recording_rejects_loss_and_replays_only_the_chosen_control_or_scroll() {
    for (source, description) in [
        (
            "AGISTACK_LESSON_BASE",
            "Learned from sanitized desktop workflow session",
        ),
        (
            "AGISTACK_LESSON_PATCH",
            "Review the recorded gesture before replay",
        ),
    ] {
        let desktop = Desktop::mount(source).await;
        for (name, chosen, neighbor, expected) in [
            (
                "exact",
                "Draft report".to_owned(),
                "Draft".to_owned(),
                "click Draft report".to_owned(),
            ),
            (
                "spaces",
                "Draft  report".to_owned(),
                "Draft report".to_owned(),
                "unresolved click".to_owned(),
            ),
            (
                "length",
                "A".repeat(96) + " preview",
                "A".repeat(96),
                "unresolved click".to_owned(),
            ),
            (
                "private",
                "Draft a@example.org".into(),
                "Draft [email]".into(),
                "unresolved click".to_owned(),
            ),
        ] {
            desktop.driver.set_controls(vec![
                button("chosen", chosen, 940.),
                button("neighbor", neighbor, 1100.),
            ]);
            let saved = desktop
                .record(
                    name,
                    json!({"action":"click","x":500,"y":500,"effect":"none"}),
                    &expected,
                    name != "exact",
                )
                .await;
            if name == "exact" {
                assert_eq!(saved["description"], description);
                assert_eq!(saved["steps"][0]["text"], "Draft report");
            }
        }
        desktop.driver.set_controls(Vec::new());
        for (name, dx, dy, expected) in [
            ("vertical", 0, 60, "scroll down 60"),
            ("diagonal", 120, 60, "scroll dx 120 dy 60"),
            ("left", -120, 60, "scroll dx -120 dy 60"),
            ("horizontal", 120, 0, "scroll dx 120 dy 0"),
        ] {
            desktop
                .record(
                    name,
                    json!({"action":"scroll","dx":dx,"dy":dy,"effect":"none"}),
                    expected,
                    dx != 0,
                )
                .await;
        }
        let actions = desktop.driver.recorded_actions();
        let invoked: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                FakeDesktopAction::DirectInvoke { control_id, .. } => Some(control_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(invoked, ["chosen"]);
        let scrolls: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                FakeDesktopAction::MouseScroll {
                    delta_x, delta_y, ..
                } => Some((*delta_x, *delta_y)),
                _ => None,
            })
            .collect();
        assert_eq!(
            scrolls,
            [(0., 60.), (0., 60.), (120., 60.), (-120., 60.), (120., 0.)]
        );
    }
}
