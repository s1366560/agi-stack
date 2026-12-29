//! TDD integration and unit tests for [`NativeSurfaceSupervisor`],
//! [`NativeSurfaceTransport`], and [`HudExclusionRegistry`].

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, ConsentInputProvenance, EmergencyStopReason, HostSurfaceTarget,
    HostToUiMessage, HudMode, NativeWindowHandle, ShutdownReason, UiToHostMessage, WindowRole,
};
use agistack_runtime::{
    DesktopConsentProposal, DesktopLeaseScope, DesktopSurfaceRequest, PrincipalContext,
    ScopedDesktopPort,
};
use serde_json::json;

#[path = "companion_supervisor_audio_tests.rs"]
mod audio_tests;
#[path = "companion_supervisor_review_tests.rs"]
mod review_tests;
#[path = "companion_supervisor_test_support.rs"]
pub(crate) mod support;
use support::{
    build_harness, fast_test_config, MockToggleCallback, MockToggleState, SpawnBehavior,
};

use crate::bridge_client::SurfaceBridgeTransport;
use crate::companion_supervisor::{CompanionToggleCallback, SupervisorConfig};
use crate::driver_fake::FakeDesktopAction;

#[tokio::test]
async fn supervisor_spawns_verifies_nonce_and_rejects_bad_nonce() {
    let bad_harness = build_harness(SupervisorConfig {
        handshake_timeout: Duration::from_millis(400),
        ..fast_test_config()
    });
    bad_harness
        .spawner
        .enqueue_behavior(SpawnBehavior::BadNonceOnly);
    let err = bad_harness
        .supervisor
        .on_plugin_activated(
            "demo.companion",
            1,
            PathBuf::from("/fake/bin/demo-ui"),
            "sha256-bad-test".into(),
            "en".into(),
        )
        .await
        .expect_err("companion with invalid nonce must be rejected");
    assert!(
        err.contains("nonce") || err.contains("auth"),
        "expected nonce/auth rejection, got: {err}"
    );
    assert!(!bad_harness.supervisor.is_connected());

    let good_harness = build_harness(fast_test_config());
    good_harness
        .spawner
        .enqueue_behavior(SpawnBehavior::RogueThenNormal);
    good_harness
        .supervisor
        .on_plugin_activated(
            "demo.companion",
            1,
            PathBuf::from("/fake/bin/demo-ui"),
            "sha256-v1".into(),
            "zh-CN".into(),
        )
        .await
        .expect("real companion with valid nonce must authenticate after rogue rejection");

    assert!(
        good_harness.spawner.rogue_rejected.load(Ordering::SeqCst),
        "rogue peer with wrong nonce must be disconnected without Welcome"
    );
    let client = good_harness
        .spawner
        .next_client(Duration::from_secs(2))
        .await;
    assert_eq!(client.request.bootstrap.plugin_id, "demo.companion");
    assert_eq!(client.request.bootstrap.locale, "zh-CN");
    assert_eq!(client.request.bootstrap.nonce.len(), 64);

    match client.recv(Duration::from_secs(2)).await {
        HostToUiMessage::Welcome {
            host_pid, snapshot, ..
        } => {
            assert_eq!(host_pid, std::process::id());
            assert_eq!(snapshot.plugin_id, "demo.companion");
            assert!(snapshot.enabled);
            assert_eq!(snapshot.generation, Some(1));
        }
        other => panic!("expected Welcome frame, got {other:?}"),
    }

    assert!(good_harness.aux_bridge.recorded_calls().iter().any(|c| {
        c.method == "companion.lifecycle" && c.params.get("companion_alive") == Some(&json!(true))
    }));
    good_harness.supervisor.shutdown().await;
}

#[tokio::test]
async fn singleton_lease_rejects_second_companion_plugin_with_surface_already_claimed() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "demo.first",
            1,
            PathBuf::from("/fake/bin/first-ui"),
            "sha-first".into(),
            "en".into(),
        )
        .await
        .expect("first companion plugin should claim singleton lease");

    let err = h
        .supervisor
        .on_plugin_activated(
            "demo.second",
            1,
            PathBuf::from("/fake/bin/second-ui"),
            "sha-second".into(),
            "en".into(),
        )
        .await
        .expect_err("second companion plugin must be rejected with surface_already_claimed");
    assert!(
        err.contains("surface_already_claimed"),
        "expected surface_already_claimed error, got: {err}"
    );
    assert_eq!(h.spawner.spawn_count(), 1);
    assert!(h.supervisor.is_connected());

    h.supervisor.on_plugin_uninstalled("demo.first").await;
    h.supervisor
        .on_plugin_activated(
            "demo.second",
            2,
            PathBuf::from("/fake/bin/second-ui"),
            "sha-second".into(),
            "en".into(),
        )
        .await
        .expect("second plugin should claim lease after first plugin uninstalled");
    assert_eq!(h.spawner.spawn_count(), 2);
    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn emergency_stop_bumps_epoch_under_10ms_even_during_500_rms_burst() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "demo.voice",
            1,
            PathBuf::from("/fake/bin/voice-ui"),
            "sha-voice".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;

    let principal = PrincipalContext::local_desktop();
    let scope = DesktopLeaseScope {
        plugin_id: "demo.voice".into(),
        generation: 1,
        lease_id: "demo.voice:1:0".into(),
    };

    let port_for_burst = Arc::clone(&h.port);
    let burst_scope = scope.clone();
    let burst_principal = principal.clone();
    let burst_task = tokio::spawn(async move {
        for i in 0..500_u32 {
            let rms = ((i % 100) as f32) / 100.0;
            let _ = port_for_burst
                .surface_call(
                    &burst_principal,
                    burst_scope.clone(),
                    DesktopSurfaceRequest::PublishHudAudioLevel { rms, muted: false },
                )
                .await;
        }
    });

    // Review Focus #2: push a critical ConsentPromptOpen concurrently with the
    // 500-frame RMS burst and assert it arrives promptly without starvation or drop.
    let port_for_consent = Arc::clone(&h.port);
    let consent_scope = scope.clone();
    let consent_principal = principal.clone();
    let consent_task = tokio::spawn(async move {
        port_for_consent
            .consent_request(
                &consent_principal,
                consent_scope,
                DesktopConsentProposal {
                    request_hash: "sha256:burst-consent".into(),
                    title: "Confirm action during RMS burst".into(),
                    summary: "Verify non-coalesced control message is never starved".into(),
                    action_kind: "click".into(),
                    preview_image_base64: None,
                    requires_scroll: false,
                    timeout_ms: Some(15_000),
                },
            )
            .await
    });

    let open_msg = client
        .recv_until(Duration::from_secs(1), |m| {
            matches!(m, HostToUiMessage::ConsentPromptOpen { .. })
        })
        .await;
    assert!(
        matches!(open_msg, HostToUiMessage::ConsentPromptOpen { .. }),
        "ConsentPromptOpen must arrive promptly during 500-frame RMS burst"
    );

    let mut epoch_rx = h.arbiter.subscribe_epoch();
    let epoch_before = *epoch_rx.borrow_and_update();
    let mut notif_rx = h.transport.subscribe_notifications();

    let port_for_burst2 = Arc::clone(&h.port);
    let burst2_scope = scope.clone();
    let burst2_principal = principal.clone();
    let burst_task2 = tokio::spawn(async move {
        for i in 0..500_u32 {
            let rms = ((i % 100) as f32) / 100.0;
            let _ = port_for_burst2
                .surface_call(
                    &burst2_principal,
                    burst2_scope.clone(),
                    DesktopSurfaceRequest::PublishHudAudioLevel { rms, muted: false },
                )
                .await;
        }
    });
    tokio::task::yield_now().await;

    let started = Instant::now();
    client.send(UiToHostMessage::EmergencyStop {
        reason: EmergencyStopReason::EscapeHotkey,
    });

    tokio::time::timeout(Duration::from_millis(200), epoch_rx.changed())
        .await
        .expect("epoch_rx must update promptly")
        .unwrap();
    let elapsed = started.elapsed();
    let epoch_after = *epoch_rx.borrow_and_update();

    assert!(epoch_after > epoch_before);
    assert!(
        elapsed < Duration::from_millis(10),
        "EmergencyStop epoch bump must complete under 10ms during 500-frame RMS burst, took {elapsed:?}"
    );

    let close_msg = client
        .recv_until(Duration::from_secs(1), |m| {
            matches!(
                m,
                HostToUiMessage::ConsentPromptClose { reason, .. } if reason == "epoch_bumped"
            )
        })
        .await;
    assert!(matches!(
        close_msg,
        HostToUiMessage::ConsentPromptClose { .. }
    ));

    let verdict = tokio::time::timeout(Duration::from_secs(1), consent_task)
        .await
        .expect("consent task must resolve on EmergencyStop")
        .unwrap()
        .unwrap();
    assert!(!verdict.approved);

    let notif = tokio::time::timeout(Duration::from_secs(1), notif_rx.recv())
        .await
        .expect("epoch.bump notification must be emitted")
        .unwrap();
    assert_eq!(notif.method, "epoch.bump");
    assert_eq!(notif.params["reason"], "escape_hotkey");

    burst_task.await.unwrap();
    burst_task2.await.unwrap();
    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn scoped_toggle_plugin_disables_enters_standby_and_reenables_while_blocking_stale_revision()
{
    let h = build_harness(fast_test_config());
    let toggle_cb = Arc::new(MockToggleCallback {
        state: StdMutex::new(MockToggleState {
            revision: 5,
            enabled: true,
            calls: Vec::new(),
        }),
        supervisor: Arc::clone(&h.supervisor),
    });
    h.supervisor
        .attach_toggle_callback(Arc::clone(&toggle_cb) as Arc<dyn CompanionToggleCallback>);
    h.supervisor.set_patch_revision(Some(5));

    h.supervisor
        .on_plugin_activated(
            "demo.toggleable",
            1,
            PathBuf::from("/fake/bin/toggle-ui"),
            "sha-toggle".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;

    client.send(UiToHostMessage::WindowHandlesUpdated {
        handles: vec![NativeWindowHandle {
            role: WindowRole::Pill,
            native_id: 77_001,
            display_id: Some("disp-1".into()),
        }],
        capture_exclusion: CaptureExclusionMode::NativeVerified,
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while h.hud_exclusion.window_ids() != vec![77_001] {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 1. Stale patch_revision must be rejected without entering Standby.
    client.send(UiToHostMessage::TogglePlugin {
        enabled: false,
        expected_patch_revision: Some(4),
    });
    let rejected_snap = client
        .recv_until(Duration::from_secs(2), |msg| {
            matches!(
                msg,
                HostToUiMessage::LifecycleSnapshot(s) if s.enabled && s.standby_notice.is_some()
            )
        })
        .await;
    if let HostToUiMessage::LifecycleSnapshot(s) = rejected_snap {
        assert!(s.enabled);
        assert!(s
            .standby_notice
            .as_deref()
            .unwrap_or_default()
            .contains("revision_conflict"));
    }
    assert_eq!(h.hud_exclusion.window_ids(), vec![77_001]);

    // 2. Valid revision disables -> enters Standby, clears HUD exclusion, keeps Tray alive.
    client.send(UiToHostMessage::TogglePlugin {
        enabled: false,
        expected_patch_revision: Some(5),
    });
    let standby_snap = client
        .recv_until(Duration::from_secs(2), |msg| {
            matches!(
                msg,
                HostToUiMessage::LifecycleSnapshot(s) if !s.enabled && s.mode == HudMode::Standby
            )
        })
        .await;
    if let HostToUiMessage::LifecycleSnapshot(s) = standby_snap {
        assert_eq!(s.plugin_id, "demo.toggleable");
        assert!(!s.enabled);
        assert_eq!(s.mode, HudMode::Standby);
    }
    assert!(h.hud_exclusion.window_ids().is_empty());
    assert!(h.supervisor.is_connected());

    // 3. Stale re-enable rejected; valid revision (6) re-enables cleanly without respawn.
    client.send(UiToHostMessage::TogglePlugin {
        enabled: true,
        expected_patch_revision: Some(5),
    });
    let _still_standby = client
        .recv_until(Duration::from_secs(2), |msg| {
            matches!(
                msg,
                HostToUiMessage::LifecycleSnapshot(s)
                    if !s.enabled && s.standby_notice.is_some()
            )
        })
        .await;

    client.send(UiToHostMessage::TogglePlugin {
        enabled: true,
        expected_patch_revision: Some(6),
    });
    let reenabled_snap = client
        .recv_until(Duration::from_secs(2), |msg| {
            matches!(
                msg,
                HostToUiMessage::LifecycleSnapshot(s) if s.enabled && s.patch_revision == Some(7)
            )
        })
        .await;
    if let HostToUiMessage::LifecycleSnapshot(s) = reenabled_snap {
        assert!(s.enabled);
        assert_ne!(s.mode, HudMode::Standby);
        assert_eq!(s.patch_revision, Some(7));
    }

    let calls = toggle_cb.state.lock().unwrap().calls.clone();
    assert_eq!(calls.len(), 4);
    assert!(calls.iter().all(|(pid, _, _)| pid == "demo.toggleable"));
    assert_eq!(h.spawner.spawn_count(), 1);

    let smuggled = r#"{"type":"toggle_plugin","enabled":false,"plugin_id":"agistack.other"}"#;
    assert!(serde_json::from_str::<UiToHostMessage>(smuggled).is_err());

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn v1_to_v2_upgrade_with_open_approval_defers_companion_swap_until_g1_drain_without_epoch_bump(
) {
    let h = build_harness(SupervisorConfig {
        min_consent_settle: Duration::from_millis(20),
        ..fast_test_config()
    });
    h.supervisor
        .on_plugin_activated(
            "demo.upgrade",
            1,
            PathBuf::from("/fake/bin/ui-v1"),
            "sha-v1".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let v1_client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome_v1 = v1_client.recv(Duration::from_secs(2)).await;

    let principal = PrincipalContext::local_desktop();
    let g1_scope = DesktopLeaseScope {
        plugin_id: "demo.upgrade".into(),
        generation: 1,
        lease_id: "demo.upgrade:1:consent".into(),
    };
    let port_for_consent = Arc::clone(&h.port);
    let consent_task = tokio::spawn(async move {
        port_for_consent
            .consent_request(
                &principal,
                g1_scope,
                DesktopConsentProposal {
                    title: "Approve payment click".into(),
                    summary: "Click Pay button".into(),
                    action_kind: "click".into(),
                    preview_image_base64: None,
                    request_hash: "req-hash-g1".into(),
                    timeout_ms: Some(15_000),
                    requires_scroll: false,
                },
            )
            .await
    });

    let request_id = match v1_client
        .recv_until(Duration::from_secs(2), |m| {
            matches!(m, HostToUiMessage::ConsentPromptOpen { .. })
        })
        .await
    {
        HostToUiMessage::ConsentPromptOpen {
            request_id,
            generation,
            ..
        } => {
            assert_eq!(generation, 1);
            request_id
        }
        _ => unreachable!(),
    };

    let epoch_before = h.arbiter.current_epoch();
    h.supervisor
        .on_plugin_activated(
            "demo.upgrade",
            2,
            PathBuf::from("/fake/bin/ui-v2"),
            "sha-v2".into(),
            "en".into(),
        )
        .await
        .unwrap();

    assert_eq!(h.spawner.spawn_count(), 1);
    assert_eq!(h.arbiter.current_epoch(), epoch_before);

    tokio::time::sleep(Duration::from_millis(30)).await;
    v1_client.send(UiToHostMessage::ConsentVerdict {
        request_id,
        approved: true,
        reason: None,
        elapsed_ms: 450,
        scroll_reached_bottom: true,
        input_provenance: ConsentInputProvenance::PhysicalClick,
    });

    let verdict = tokio::time::timeout(Duration::from_secs(2), consent_task)
        .await
        .expect("G1 consent task must finish")
        .unwrap()
        .unwrap();
    assert!(verdict.approved);
    assert!(verdict.token.is_some());
    assert_eq!(h.spawner.spawn_count(), 1);

    h.port
        .release_plugin_generation("demo.upgrade", 1)
        .await
        .unwrap();

    let v1_shutdown = v1_client
        .recv_until(Duration::from_secs(2), |m| {
            matches!(
                m,
                HostToUiMessage::Shutdown {
                    reason: ShutdownReason::Replaced
                }
            )
        })
        .await;
    assert_eq!(
        v1_shutdown,
        HostToUiMessage::Shutdown {
            reason: ShutdownReason::Replaced
        }
    );

    let v2_client = h.spawner.next_client(Duration::from_secs(2)).await;
    assert_eq!(v2_client.request.program_sha256, "sha-v2");
    assert_eq!(v2_client.request.generation, 2);
    match v2_client.recv(Duration::from_secs(2)).await {
        HostToUiMessage::Welcome { snapshot, .. } => {
            assert_eq!(snapshot.generation, Some(2));
            assert!(snapshot.enabled);
        }
        other => panic!("expected V2 Welcome frame, got {other:?}"),
    }
    assert_eq!(h.arbiter.current_epoch(), epoch_before);
    assert_eq!(h.spawner.spawn_count(), 2);

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn companion_crash_bumps_epoch_cancels_consent_releases_modifiers_and_respects_restart_cap() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "demo.crash",
            1,
            PathBuf::from("/fake/bin/crash-ui"),
            "sha-crash".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let c0 = h.spawner.next_client(Duration::from_secs(2)).await;
    let _ = c0.recv(Duration::from_secs(2)).await;

    h.driver.hold_modifier("Control");
    let principal = PrincipalContext::local_desktop();
    let scope = DesktopLeaseScope {
        plugin_id: "demo.crash".into(),
        generation: 1,
        lease_id: "demo.crash:1:consent".into(),
    };
    let port_for_consent = Arc::clone(&h.port);
    let consent_task = tokio::spawn(async move {
        port_for_consent
            .consent_request(
                &principal,
                scope,
                DesktopConsentProposal {
                    title: "Confirm action".into(),
                    summary: "Sensitive step".into(),
                    action_kind: "click".into(),
                    preview_image_base64: None,
                    request_hash: "req-crash-1".into(),
                    timeout_ms: Some(15_000),
                    requires_scroll: false,
                },
            )
            .await
    });
    let _prompt = c0
        .recv_until(Duration::from_secs(2), |m| {
            matches!(m, HostToUiMessage::ConsentPromptOpen { .. })
        })
        .await;

    let epoch_before = h.arbiter.current_epoch();
    h.spawner
        .enqueue_behavior(SpawnBehavior::CrashImmediatelyAfterHello);
    h.spawner
        .enqueue_behavior(SpawnBehavior::CrashImmediatelyAfterHello);
    h.spawner
        .enqueue_behavior(SpawnBehavior::CrashImmediatelyAfterHello);

    c0.simulate_crash(139);

    let verdict = tokio::time::timeout(Duration::from_secs(2), consent_task)
        .await
        .expect("open consent must abort immediately on companion crash")
        .unwrap()
        .unwrap();
    assert!(!verdict.approved);
    assert!(h.arbiter.current_epoch() > epoch_before);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let companion_dead_notified = h.aux_bridge.recorded_calls().iter().any(|c| {
            c.method == "companion.lifecycle"
                && c.params.get("companion_alive") == Some(&json!(false))
        });
        if companion_dead_notified && h.spawner.spawn_count() == 4 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected 4 total spawns and companion_alive=false, got spawns={} calls={:?}",
            h.spawner.spawn_count(),
            h.aux_bridge.recorded_calls()
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(h.spawner.spawn_count(), 4);
    assert!(h.driver.held_modifiers().is_empty());
    assert!(h
        .driver
        .recorded_actions()
        .contains(&FakeDesktopAction::ReleaseAllModifiers));

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn request_quit_standby_and_request_quit_app_emit_aux_bridge_lifecycle_events() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "demo.lifecycle",
            1,
            PathBuf::from("/fake/bin/lifecycle-ui"),
            "sha-life".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;

    client.send(UiToHostMessage::OpenHostSurface {
        target: HostSurfaceTarget::Main,
    });
    client.send(UiToHostMessage::OpenHostSurface {
        target: HostSurfaceTarget::Workbench,
    });
    client.send(UiToHostMessage::OpenHostSurface {
        target: HostSurfaceTarget::Settings,
    });
    client.send(UiToHostMessage::RequestQuitApp {});

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let calls = h.aux_bridge.recorded_calls();
        let has_focus = calls.iter().any(|c| c.method == "window.focus_main");
        let has_wb = calls
            .iter()
            .any(|c| c.method == "window.open_view" && c.params["target"] == "workbench");
        let has_settings = calls
            .iter()
            .any(|c| c.method == "window.open_view" && c.params["target"] == "settings");
        let has_quit = calls.iter().any(|c| c.method == "app.quit");
        if has_focus && has_wb && has_settings && has_quit {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "missing expected aux bridge calls: {calls:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let epoch_before = h.arbiter.current_epoch();
    client.send(UiToHostMessage::RequestQuitStandby {});
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(h.supervisor.is_connected());

    h.supervisor.on_plugin_disabled("demo.lifecycle").await;
    let _standby = client
        .recv_until(
            Duration::from_secs(2),
            |m| matches!(m, HostToUiMessage::LifecycleSnapshot(s) if !s.enabled),
        )
        .await;

    client.send(UiToHostMessage::RequestQuitStandby {});
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let alive_false = h.aux_bridge.recorded_calls().iter().any(|c| {
            c.method == "companion.lifecycle"
                && c.params.get("companion_alive") == Some(&json!(false))
        });
        if alive_false && !h.supervisor.is_connected() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.arbiter.current_epoch(), epoch_before);

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn pre_welcome_handoff_keeps_v1_alive_when_v2_handshake_fails() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "demo.handoff",
            1,
            PathBuf::from("/fake/bin/v1"),
            "sha-v1".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let v1 = h.spawner.next_client(Duration::from_secs(2)).await;
    let _ = v1.recv(Duration::from_secs(2)).await;
    assert!(h.supervisor.is_connected());

    // Queue V2 to hang before Hello: Pre-Welcome Handoff must fail and leave V1 running!
    h.spawner.enqueue_behavior(SpawnBehavior::HangBeforeHello);
    let err = h
        .supervisor
        .on_plugin_activated(
            "demo.handoff",
            2,
            PathBuf::from("/fake/bin/v2-broken"),
            "sha-v2-broken".into(),
            "en".into(),
        )
        .await
        .expect_err("broken V2 must fail pre-Welcome handoff");
    assert!(!err.is_empty());
    assert!(
        h.supervisor.is_connected(),
        "V1 companion must remain live when V2 fails Hello"
    );
    let emitted_false = h.aux_bridge.recorded_calls().iter().any(|c| {
        c.method == "companion.lifecycle"
            && c.params.get("companion_alive") == Some(&json!(false))
    });
    assert!(
        !emitted_false,
        "failed V2 pre-Welcome handoff must NOT emit companion_alive=false"
    );

    h.supervisor.shutdown().await;
}

