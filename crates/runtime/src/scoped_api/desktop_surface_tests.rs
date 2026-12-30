use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::executor::block_on;
use serde_json::{json, Value};

use crate::context::{RuntimeError, RuntimeResult};
use crate::host_api::{HostKernel, ZeroPrivilegePlugin};
use crate::manifest::{PluginManifestV2, PluginRuntimeKind};
use crate::scoped_api::ScopedHostApi;
use crate::security::PrincipalContext;
use crate::{
    DesktopLeaseScope, DesktopOverlayBadge, DesktopOverlayPrimitive, DesktopSurfaceRequest,
    DesktopSurfaceResponse, ScopedDesktopPort, MAX_DESKTOP_HUD_TRANSCRIPT_CHARS,
    MAX_DESKTOP_OVERLAY_BADGES, MAX_DESKTOP_OVERLAY_PRIMITIVES,
};

#[derive(Default)]
struct RecordingSurfacePort {
    requests: Mutex<Vec<DesktopSurfaceRequest>>,
}

impl RecordingSurfacePort {
    fn recorded_requests(&self) -> Vec<DesktopSurfaceRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ScopedDesktopPort for RecordingSurfacePort {
    async fn surface_call(
        &self,
        _principal: &PrincipalContext,
        _scope: DesktopLeaseScope,
        request: DesktopSurfaceRequest,
    ) -> RuntimeResult<DesktopSurfaceResponse> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(DesktopSurfaceResponse::ok(json!({ "request": request })))
    }

    async fn release_plugin_generation(
        &self,
        _plugin_id: &str,
        _generation: u64,
    ) -> RuntimeResult<()> {
        Ok(())
    }

    async fn revoke_plugin(&self, _plugin_id: &str) -> RuntimeResult<()> {
        Ok(())
    }
}

struct SurfaceCapturePlugin {
    id: String,
    parallel: bool,
    caps: Vec<String>,
    slot: Arc<Mutex<Option<ScopedHostApi>>>,
}

#[async_trait]
impl ZeroPrivilegePlugin for SurfaceCapturePlugin {
    fn manifest(&self) -> PluginManifestV2 {
        let mut manifest =
            PluginManifestV2::new(&self.id, &self.id, "1.0.0", PluginRuntimeKind::NativeModule);
        if self.parallel {
            manifest.schema_version = "2.1".into();
            manifest.runtime.parallel = true;
        }
        manifest.permissions.required = self.caps.clone();
        manifest
    }

    async fn activate(&self, host: &ScopedHostApi) -> RuntimeResult<()> {
        *self.slot.lock().unwrap() = Some(host.clone());
        Ok(())
    }
}

async fn mount_surface_plugin(
    kernel: &HostKernel,
    id: &str,
    parallel: bool,
    caps: &[&str],
) -> ScopedHostApi {
    let slot = Arc::new(Mutex::new(None));
    let plugin = Arc::new(SurfaceCapturePlugin {
        id: id.into(),
        parallel,
        caps: caps.iter().map(|c| (*c).to_string()).collect(),
        slot: Arc::clone(&slot),
    });
    kernel.mount_plugin(plugin, None, None).await.unwrap();
    let api = slot.lock().unwrap().take().unwrap();
    api
}

fn sample_hud_and_overlay_requests() -> Vec<(&'static str, DesktopSurfaceRequest)> {
    vec![
        (
            "publish_hud_state",
            DesktopSurfaceRequest::PublishHudState {
                mode: "listening".into(),
                voice_active: true,
                voice_muted: false,
                sharing: None,
                realtime_available: true,
                model_available: true,
                window_locked: true,
                locked_window_title: Some("Notes".into()),
                locale: "zh-CN".into(),
                hotkey: Some("CommandOrControl+Shift+Space".into()),
                show_overlay_marks: true,
                status_label: Some("Listening".into()),
            },
        ),
        (
            "publish_hud_transcript",
            DesktopSurfaceRequest::PublishHudTranscript {
                seq: 7,
                speaker: "user".into(),
                text: "Export the report as PDF".into(),
                is_final: false,
                clear: false,
            },
        ),
        (
            "publish_hud_audio_level",
            DesktopSurfaceRequest::PublishHudAudioLevel {
                rms: 0.42,
                muted: false,
            },
        ),
        (
            "publish_hud_note",
            DesktopSurfaceRequest::PublishHudNote {
                kind: "trouble".into(),
                code: Some("realtime_not_configured".into()),
                message: "Configure a realtime model first.".into(),
                needs_hand: true,
            },
        ),
        (
            "overlay_batch",
            DesktopSurfaceRequest::OverlayBatch {
                primitives: vec![
                    DesktopOverlayPrimitive::Clear { id: None },
                    DesktopOverlayPrimitive::Pointer {
                        id: Some("ptr-1".into()),
                        x: 120.5,
                        y: 240.0,
                        label: Some("Cursor".into()),
                        color: Some("#22c55e".into()),
                        duration_ms: Some(1200),
                    },
                    DesktopOverlayPrimitive::Tap {
                        id: Some("tap-1".into()),
                        x: 320.0,
                        y: 180.0,
                        color: Some("#3b82f6".into()),
                        duration_ms: Some(600),
                    },
                    DesktopOverlayPrimitive::Badges {
                        id: Some("badges-1".into()),
                        items: vec![DesktopOverlayBadge {
                            number: 1,
                            x: 10.0,
                            y: 20.0,
                            width: 80.0,
                            height: 28.0,
                            label: Some("Submit".into()),
                        }],
                        color: Some("#f59e0b".into()),
                        duration_ms: Some(5000),
                    },
                    DesktopOverlayPrimitive::Label {
                        id: Some("lbl-1".into()),
                        x: 50.0,
                        y: 60.0,
                        text: "Target button".into(),
                        color: Some("#ffffff".into()),
                        duration_ms: None,
                    },
                    DesktopOverlayPrimitive::Box {
                        id: Some("box-1".into()),
                        x: 10.0,
                        y: 20.0,
                        width: 200.0,
                        height: 90.0,
                        label: Some("Form".into()),
                        color: Some("#0ea5e9".into()),
                        duration_ms: Some(1500),
                    },
                    DesktopOverlayPrimitive::Line {
                        id: Some("line-1".into()),
                        x1: 0.0,
                        y1: 0.0,
                        x2: 100.0,
                        y2: 50.0,
                        color: Some("#ef4444".into()),
                        duration_ms: Some(800),
                    },
                ],
            },
        ),
    ]
}

#[test]
fn desktop_surface_hud_and_overlay_batch_variants_roundtrip_and_require_surface_cap() {
    assert_eq!(MAX_DESKTOP_OVERLAY_BADGES, 64);
    assert_eq!(MAX_DESKTOP_OVERLAY_PRIMITIVES, 128);
    assert_eq!(MAX_DESKTOP_HUD_TRANSCRIPT_CHARS, 512);
    assert!(DesktopSurfaceRequest::QueryState.is_read_only());

    let requests = sample_hud_and_overlay_requests();

    // 1. Serde roundtrip + non-read-only invariant for all 5 variants and all 7 overlay primitives.
    for (expected_kind, req) in &requests {
        assert!(
            !req.is_read_only(),
            "surface variant '{expected_kind}' must not be read-only"
        );
        let serialized: Value = serde_json::to_value(req).expect("serialize surface request");
        assert_eq!(serialized["kind"], *expected_kind);
        let roundtripped: DesktopSurfaceRequest =
            serde_json::from_value(serialized).expect("deserialize surface request");
        assert_eq!(&roundtripped, req);
    }

    let note_json = serde_json::to_value(&requests[3].1).unwrap();
    assert_eq!(note_json["kind"], "publish_hud_note");
    assert_eq!(note_json["note_kind"], "trouble");

    // Verify all 7 DesktopOverlayPrimitive serde kind tags.
    let overlay_json = serde_json::to_value(&requests[4].1).unwrap();
    let primitive_kinds: Vec<&str> = overlay_json["primitives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        primitive_kinds,
        vec!["clear", "pointer", "tap", "badges", "label", "box", "line"]
    );

    block_on(async {
        let principal = PrincipalContext::local_desktop();
        let kernel = HostKernel::new("desktop");
        let port = Arc::new(RecordingSurfacePort::default());
        kernel.attach_desktop_port(Arc::clone(&port) as Arc<dyn ScopedDesktopPort>);

        // 2. Fail closed without "desktop:surface" capability.
        let denied_api = mount_surface_plugin(&kernel, "demo.no_surface", false, &[]).await;
        for (_, req) in &requests {
            let err = denied_api
                .desktop_surface_call(&principal, req.clone())
                .await
                .expect_err("must fail closed without desktop:surface");
            assert!(matches!(
                err,
                RuntimeError::PermissionDenied { ref capability, .. }
                    if capability == "desktop:surface"
            ));
        }
        assert!(port.recorded_requests().is_empty());

        // 3. Fail closed during parallel candidate preparation even with "desktop:surface",
        //    and succeed once published.
        let batch = kernel
            .defer_lifecycle(["demo.hud_companion"].into_iter())
            .unwrap();
        let granted_api = batch
            .view()
            .run(async {
                let api =
                    mount_surface_plugin(&kernel, "demo.hud_companion", true, &["desktop:surface"])
                        .await;
                assert!(api.private_candidate());
                for (_, req) in &requests {
                    let err = api
                        .desktop_surface_call(&principal, req.clone())
                        .await
                        .expect_err("candidate preparation must block mutating HUD/overlay calls");
                    assert!(matches!(err, RuntimeError::PermissionDenied { .. }));
                }
                api
            })
            .await;

        batch.commit().await;
        assert!(!granted_api.private_candidate());
        for (_, req) in &requests {
            let resp = granted_api
                .desktop_surface_call(&principal, req.clone())
                .await
                .expect("published plugin with desktop:surface should succeed");
            assert!(resp.ok);
        }
        assert_eq!(port.recorded_requests().len(), requests.len());
    });
}
