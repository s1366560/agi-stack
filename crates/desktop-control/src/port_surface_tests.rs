//! Unit tests for generic HUD / OverlayBatch surface RPC mapping & validation
//! and generic `desktop.surface.voice_control` / `desktop.surface.prompt_submitted`
//! Host EventBus forwarding.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_runtime::{
    DesktopLeaseScope, DesktopOverlayBadge, DesktopOverlayPrimitive, DesktopSurfaceRequest,
    EffectStack, HostKernel, PrincipalContext, ScopedDesktopPort,
};
use serde_json::{json, Value};

use super::DesktopControlPort;
use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{FakeSurfaceBridge, SurfaceBridgeTransport};
use crate::consent::ConsentTokenRegistry;
use crate::driver::DesktopNativeDriver;
use crate::driver_fake::FakeDesktopDriver;
use crate::{TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED, TOPIC_DESKTOP_SURFACE_VOICE_CONTROL};

fn test_scope() -> DesktopLeaseScope {
    DesktopLeaseScope {
        plugin_id: "demo.surface".into(),
        generation: 3,
        lease_id: "demo.surface:3:0".into(),
    }
}

fn make_badges(count: usize) -> Vec<DesktopOverlayBadge> {
    (0..count)
        .map(|i| DesktopOverlayBadge {
            number: (i + 1) as u32,
            x: (i * 20) as f64,
            y: 12.0,
            width: 32.0,
            height: 24.0,
            label: Some(format!("Control {}", i + 1)),
        })
        .collect()
}

#[tokio::test]
async fn host_event_bridge_forwards_voice_control_and_prompt_submitted() {
    let kernel = HostKernel::new("desktop");
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let port = Arc::new(DesktopControlPort::new(
        Arc::clone(&arbiter),
        Arc::new(ConsentTokenRegistry::new()),
        Arc::new(FakeDesktopDriver::new()) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    ));
    port.attach_host_event_bridge(kernel.clone());

    let seen = Arc::new(StdMutex::new(Vec::<(String, String, Value)>::new()));
    let effects = EffectStack::new();
    for topic in [
        TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
        TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED,
    ] {
        let seen_clone = Arc::clone(&seen);
        kernel.events().subscribe(
            "test.listener",
            topic,
            "*",
            Arc::new(move |env| {
                let seen_clone = Arc::clone(&seen_clone);
                Box::pin(async move {
                    seen_clone
                        .lock()
                        .unwrap()
                        .push((env.topic, env.source_plugin, env.payload));
                })
            }),
            &effects,
        );
    }

    // Invalid voice action and blank prompt must be dropped fail-closed.
    bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": "demo.surface",
            "generation": 3,
            "action": "bogus_action"
        }),
    );
    bridge.emit_notification(
        "surface.prompt_submitted",
        json!({
            "plugin_id": "demo.surface",
            "generation": 3,
            "text": "   ",
            "reset_session": false
        }),
    );

    // Valid voice control actions and prompt submissions must forward with scoped metadata.
    let actions = [
        "start",
        "stop",
        "toggle",
        "interrupt",
        "mute",
        "unmute",
        "stop_sharing",
        "start_sharing",
    ];
    for action in actions {
        bridge.emit_notification(
            "surface.voice_control",
            json!({
                "plugin_id": "demo.surface",
                "generation": 3,
                "action": action,
                "timestamp_ms": 1700000000
            }),
        );
    }
    bridge.emit_notification(
        "surface.prompt_submitted",
        json!({
            "plugin_id": "demo.surface",
            "generation": 3,
            "text": "Export the quarterly report to PDF",
            "reset_session": true,
            "timestamp_ms": 1700000001
        }),
    );
    bridge.emit_notification(
        "surface.prompt_submitted",
        json!({
            "plugin_id": "demo.surface",
            "generation": 4,
            "text": "Continue with the active draft"
        }),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while seen.lock().unwrap().len() < actions.len() + 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "missing forwarded surface events, got {:?}",
            *seen.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let events = seen.lock().unwrap().clone();
    assert_eq!(events.len(), actions.len() + 2);
    assert!(events.iter().all(|(_, src, _)| src == "host"));

    for action in actions {
        assert!(
            events.iter().any(|(topic, _, payload)| {
                topic == TOPIC_DESKTOP_SURFACE_VOICE_CONTROL
                    && payload["plugin_id"] == "demo.surface"
                    && payload["generation"] == 3
                    && payload["action"] == action
                    && payload["timestamp_ms"] == 1700000000
            }),
            "missing forwarded voice_control action '{action}'"
        );
    }
    assert!(events.iter().any(|(topic, _, payload)| {
        topic == TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED
            && payload["plugin_id"] == "demo.surface"
            && payload["generation"] == 3
            && payload["text"] == "Export the quarterly report to PDF"
            && payload["reset_session"] == true
            && payload["timestamp_ms"] == 1700000001
    }));
    assert!(events.iter().any(|(topic, _, payload)| {
        topic == TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED
            && payload["plugin_id"] == "demo.surface"
            && payload["generation"] == 4
            && payload["text"] == "Continue with the active draft"
            && payload["reset_session"] == false
            && payload["timestamp_ms"].is_null()
    }));

    effects.dispose().await;
}

#[tokio::test]
async fn surface_call_forwards_hud_and_overlay_batch_rpc() {
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let port = DesktopControlPort::new(
        Arc::new(DesktopHardwareArbiter::new()),
        Arc::new(ConsentTokenRegistry::new()),
        Arc::new(FakeDesktopDriver::new()) as Arc<dyn DesktopNativeDriver>,
        Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
    );
    let principal = PrincipalContext::local_desktop();

    // 1. PublishHudState forwards valid state and rejects invalid mode or empty locale.
    let bad_mode = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudState {
                mode: "unknown_mode".into(),
                voice_active: false,
                voice_muted: false,
                sharing: None,
                realtime_available: false,
                model_available: false,
                window_locked: false,
                locked_window_title: None,
                locale: "en".into(),
                hotkey: None,
                show_overlay_marks: true,
                status_label: None,
            },
        )
        .await
        .unwrap();
    assert!(!bad_mode.ok);
    assert!(bridge.recorded_calls().is_empty());

    let bad_locale = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudState {
                mode: "idle".into(),
                voice_active: false,
                voice_muted: false,
                sharing: None,
                realtime_available: false,
                model_available: false,
                window_locked: false,
                locked_window_title: None,
                locale: "   ".into(),
                hotkey: None,
                show_overlay_marks: true,
                status_label: None,
            },
        )
        .await
        .unwrap();
    assert!(!bad_locale.ok);
    assert!(bridge.recorded_calls().is_empty());

    let state_ok = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudState {
                mode: "listening".into(),
                voice_active: true,
                voice_muted: false,
                sharing: None,
                realtime_available: true,
                model_available: true,
                window_locked: true,
                locked_window_title: Some("Budget.xlsx".into()),
                locale: "zh-CN".into(),
                hotkey: Some("CommandOrControl+Shift+Space".into()),
                show_overlay_marks: true,
                status_label: Some("Listening".into()),
            },
        )
        .await
        .unwrap();
    assert!(state_ok.ok, "PublishHudState failed: {:?}", state_ok.error);

    // 2. PublishHudTranscript enforces <= 512 Unicode scalar chars and valid speaker.
    let long_cjk = "\u{4f60}".repeat(513);
    let too_long = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudTranscript {
                seq: 1,
                speaker: "user".into(),
                text: long_cjk,
                is_final: false,
                clear: false,
            },
        )
        .await
        .unwrap();
    assert!(!too_long.ok);

    let bad_speaker = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudTranscript {
                seq: 1,
                speaker: "system".into(),
                text: "hello".into(),
                is_final: true,
                clear: false,
            },
        )
        .await
        .unwrap();
    assert!(!bad_speaker.ok);

    let exact_512_cjk = "\u{4f60}".repeat(512);
    let transcript_ok = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudTranscript {
                seq: 2,
                speaker: "assistant".into(),
                text: exact_512_cjk.clone(),
                is_final: true,
                clear: false,
            },
        )
        .await
        .unwrap();
    assert!(
        transcript_ok.ok,
        "512-char CJK transcript should succeed: {:?}",
        transcript_ok.error
    );

    let clear_ok = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudTranscript {
                seq: 3,
                speaker: "user".into(),
                text: String::new(),
                is_final: true,
                clear: true,
            },
        )
        .await
        .unwrap();
    assert!(clear_ok.ok);

    // 3. PublishHudAudioLevel rejects NaN/Inf and clamps finite rms to [0.0, 1.0].
    for non_finite in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let resp = port
            .surface_call(
                &principal,
                test_scope(),
                DesktopSurfaceRequest::PublishHudAudioLevel {
                    rms: non_finite,
                    muted: false,
                },
            )
            .await
            .unwrap();
        assert!(!resp.ok, "non-finite rms {non_finite} must fail closed");
    }

    let audio_high = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudAudioLevel {
                rms: 1.75,
                muted: true,
            },
        )
        .await
        .unwrap();
    assert!(audio_high.ok);

    let audio_low = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudAudioLevel {
                rms: -0.25,
                muted: false,
            },
        )
        .await
        .unwrap();
    assert!(audio_low.ok);

    // 4. PublishHudNote validates kind in {"reply", "action", "trouble"}.
    let bad_note = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudNote {
                kind: "debug".into(),
                code: None,
                message: "nope".into(),
                needs_hand: false,
            },
        )
        .await
        .unwrap();
    assert!(!bad_note.ok);

    let note_ok = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::PublishHudNote {
                kind: "trouble".into(),
                code: Some("realtime_not_configured".into()),
                message: "Voice model not configured".into(),
                needs_hand: true,
            },
        )
        .await
        .unwrap();
    assert!(note_ok.ok);

    // 5. OverlayBatch enforces <= 64 badges, <= 128 primitives, non-empty, finite/valid geometry.
    let invalid_batches = vec![
        // Empty primitives list
        vec![],
        // Empty badges primitive
        vec![DesktopOverlayPrimitive::Badges {
            id: None,
            items: vec![],
            color: None,
            duration_ms: None,
        }],
        // 65 badges in one primitive
        vec![DesktopOverlayPrimitive::Badges {
            id: None,
            items: make_badges(65),
            color: None,
            duration_ms: None,
        }],
        // 40 + 25 = 65 badges split across two primitives
        vec![
            DesktopOverlayPrimitive::Badges {
                id: Some("a".into()),
                items: make_badges(40),
                color: None,
                duration_ms: None,
            },
            DesktopOverlayPrimitive::Badges {
                id: Some("b".into()),
                items: make_badges(25),
                color: None,
                duration_ms: None,
            },
        ],
        // 129 primitives exceeds 128-primitive batch cap
        (0..129)
            .map(|i| DesktopOverlayPrimitive::Tap {
                id: None,
                x: i as f64,
                y: 10.0,
                color: None,
                duration_ms: None,
            })
            .collect(),
        // Negative badge width
        vec![DesktopOverlayPrimitive::Badges {
            id: None,
            items: vec![DesktopOverlayBadge {
                number: 1,
                x: 0.0,
                y: 0.0,
                width: -5.0,
                height: 10.0,
                label: None,
            }],
            color: None,
            duration_ms: None,
        }],
        // NaN box height
        vec![DesktopOverlayPrimitive::Box {
            id: None,
            x: 10.0,
            y: 10.0,
            width: 20.0,
            height: f64::NAN,
            label: None,
            color: None,
            duration_ms: None,
        }],
        // Zero-width box
        vec![DesktopOverlayPrimitive::Box {
            id: None,
            x: 10.0,
            y: 10.0,
            width: 0.0,
            height: 20.0,
            label: None,
            color: None,
            duration_ms: None,
        }],
        // Blank label text
        vec![DesktopOverlayPrimitive::Label {
            id: None,
            x: 10.0,
            y: 20.0,
            text: "   ".into(),
            color: None,
            duration_ms: None,
        }],
        // Infinite line coordinate
        vec![DesktopOverlayPrimitive::Line {
            id: None,
            x1: 0.0,
            y1: 0.0,
            x2: f64::INFINITY,
            y2: 10.0,
            color: None,
            duration_ms: None,
        }],
    ];

    let calls_before_invalid = bridge.recorded_calls().len();
    for (idx, bad_primitives) in invalid_batches.into_iter().enumerate() {
        let resp = port
            .surface_call(
                &principal,
                test_scope(),
                DesktopSurfaceRequest::OverlayBatch {
                    primitives: bad_primitives,
                },
            )
            .await
            .unwrap();
        assert!(!resp.ok, "invalid OverlayBatch case {idx} must fail closed");
    }
    assert_eq!(
        bridge.recorded_calls().len(),
        calls_before_invalid,
        "invalid OverlayBatch requests must never reach the bridge"
    );

    // Valid OverlayBatch with exactly 64 badges + Clear + Box + Pointer + Tap + Label + Line
    let batch_ok = port
        .surface_call(
            &principal,
            test_scope(),
            DesktopSurfaceRequest::OverlayBatch {
                primitives: vec![
                    DesktopOverlayPrimitive::Clear { id: None },
                    DesktopOverlayPrimitive::Badges {
                        id: Some("controls".into()),
                        items: make_badges(64),
                        color: Some("#f59e0b".into()),
                        duration_ms: Some(4000),
                    },
                    DesktopOverlayPrimitive::Pointer {
                        id: None,
                        x: -200.0,
                        y: 150.0,
                        label: Some("Left monitor".into()),
                        color: None,
                        duration_ms: Some(500),
                    },
                    DesktopOverlayPrimitive::Box {
                        id: Some("focus".into()),
                        x: 20.0,
                        y: 30.0,
                        width: 140.0,
                        height: 44.0,
                        label: None,
                        color: None,
                        duration_ms: None,
                    },
                ],
            },
        )
        .await
        .unwrap();
    assert!(
        batch_ok.ok,
        "valid 64-badge OverlayBatch failed: {:?}",
        batch_ok.error
    );

    let calls = bridge.recorded_calls();
    assert_eq!(calls.len(), 7);
    assert_eq!(calls[0].method, "surface.publish_hud_state");
    assert_eq!(calls[0].params["mode"], "listening");
    assert_eq!(calls[0].params["locked_window_title"], "Budget.xlsx");
    assert_eq!(calls[0].params["status_label"], "Listening");

    assert_eq!(calls[1].method, "surface.publish_hud_transcript");
    assert_eq!(calls[1].params["seq"], 2);
    assert_eq!(calls[1].params["speaker"], "assistant");
    assert_eq!(calls[1].params["text"], exact_512_cjk);
    assert_eq!(calls[1].params["is_final"], true);
    assert_eq!(calls[1].params["clear"], false);

    assert_eq!(calls[2].method, "surface.publish_hud_transcript");
    assert_eq!(calls[2].params["clear"], true);

    assert_eq!(calls[3].method, "surface.publish_hud_audio_level");
    assert_eq!(calls[3].params["rms"], 1.0);
    assert_eq!(calls[3].params["muted"], true);

    assert_eq!(calls[4].method, "surface.publish_hud_audio_level");
    assert_eq!(calls[4].params["rms"], 0.0);
    assert_eq!(calls[4].params["muted"], false);

    assert_eq!(calls[5].method, "surface.publish_hud_note");
    assert_eq!(calls[5].params["kind"], "trouble");
    assert_eq!(calls[5].params["code"], "realtime_not_configured");
    assert_eq!(calls[5].params["needs_hand"], true);

    assert_eq!(calls[6].method, "surface.overlay_batch");
    let forwarded_primitives = calls[6].params["primitives"].as_array().unwrap();
    assert_eq!(forwarded_primitives.len(), 4);
    assert_eq!(forwarded_primitives[1]["kind"], "badges");
    assert_eq!(
        forwarded_primitives[1]["items"].as_array().unwrap().len(),
        64
    );
}
