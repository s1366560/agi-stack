//! Additional covering tests for Task 4 review findings (Fixes #3, #5, #6, #8)
//! plus HUD exclusion and OS companion environment sanitization tests.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    CaptureExclusionMode, HostToUiMessage, HudMode, NativeWindowHandle, UiToHostMessage, WindowRole,
};
use agistack_runtime::{
    DesktopConsentProposal, DesktopLeaseScope, PrincipalContext, ScopedDesktopPort,
};
use serde_json::json;

use super::support::{
    build_harness, fast_test_config, MockToggleCallback, MockToggleState, SpawnBehavior,
};
use crate::companion_supervisor::{
    build_companion_command, CompanionToggleCallback, SupervisorConfig, COMPANION_ALLOWED_ENV_VARS,
};

#[tokio::test]
async fn disable_and_uninstall_return_promptly_during_crash_recovery_backoff_and_handshake() {
    // Part A: disable during a 10-second crash-recovery backoff sleep returns in < 250 ms.
    let h1 = build_harness(SupervisorConfig {
        handshake_timeout: Duration::from_secs(10),
        max_restarts: 3,
        restart_backoff: vec![Duration::from_secs(10)],
        ..fast_test_config()
    });
    h1.supervisor
        .on_plugin_activated(
            "demo.backoff",
            1,
            PathBuf::from("/fake/bin/backoff-ui"),
            "sha-backoff".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let c1 = h1.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = c1.recv(Duration::from_secs(2)).await;

    c1.simulate_crash(139);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while h1.supervisor.is_connected() {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let started = Instant::now();
    h1.supervisor.on_plugin_disabled("demo.backoff").await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "on_plugin_disabled must not stall behind crash backoff sleep, took {elapsed:?}"
    );
    assert!(
        !h1.supervisor.has_active_lease(),
        "disabling while no live session exists must release the singleton lease"
    );
    let h1_lifecycle: Vec<bool> = h1
        .aux_bridge
        .recorded_calls()
        .into_iter()
        .filter(|c| c.method == "companion.lifecycle")
        .filter_map(|c| c.params.get("companion_alive").and_then(|v| v.as_bool()))
        .collect();
    assert_eq!(
        h1_lifecycle.last(),
        Some(&false),
        "disabling during crash backoff must emit companion_alive=false to aux_bridge: {h1_lifecycle:?}"
    );
    assert_eq!(h1.spawner.spawn_count(), 1);
    h1.supervisor.shutdown().await;

    // Part B: uninstall during a hanging 10-second crash-respawn handshake returns in < 250 ms.
    let h2 = build_harness(SupervisorConfig {
        handshake_timeout: Duration::from_secs(10),
        max_restarts: 3,
        restart_backoff: vec![Duration::from_millis(10)],
        ..fast_test_config()
    });
    h2.spawner.enqueue_behavior(SpawnBehavior::Normal);
    h2.spawner.enqueue_behavior(SpawnBehavior::HangBeforeHello);
    h2.supervisor
        .on_plugin_activated(
            "demo.hang",
            1,
            PathBuf::from("/fake/bin/hang-ui"),
            "sha-hang".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let c2 = h2.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = c2.recv(Duration::from_secs(2)).await;

    c2.simulate_crash(139);
    // Wait until the hanging respawn attempt has been spawned and is mid-handshake.
    let _hanging_respawn = h2.spawner.next_client(Duration::from_secs(2)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let started = Instant::now();
    h2.supervisor.on_plugin_uninstalled("demo.hang").await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "on_plugin_uninstalled must cancel hanging crash-respawn handshake promptly, took {elapsed:?}"
    );
    assert!(!h2.supervisor.has_active_lease());
    h2.supervisor.shutdown().await;

    // Part C: cancelling in-flight crash backoff via on_plugin_activated (Action::RespawnOwned)
    // that then fails handshake must also emit companion_alive=false to aux_bridge.
    let h3 = build_harness(SupervisorConfig {
        handshake_timeout: Duration::from_millis(200),
        max_restarts: 3,
        restart_backoff: vec![Duration::from_secs(10)],
        ..fast_test_config()
    });
    h3.spawner.enqueue_behavior(SpawnBehavior::Normal);
    h3.spawner.enqueue_behavior(SpawnBehavior::BadNonceOnly);
    h3.supervisor
        .on_plugin_activated(
            "demo.respawn",
            1,
            PathBuf::from("/fake/bin/respawn-v1"),
            "sha-v1".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let c3 = h3.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = c3.recv(Duration::from_secs(2)).await;

    c3.simulate_crash(139);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while h3.supervisor.is_connected() {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let err = h3
        .supervisor
        .on_plugin_activated(
            "demo.respawn",
            2,
            PathBuf::from("/fake/bin/respawn-v2"),
            "sha-v2".into(),
            "en".into(),
        )
        .await
        .expect_err("bad-nonce Action::RespawnOwned must fail");
    assert!(
        err.contains("companion_auth_failed"),
        "unexpected err: {err}"
    );
    let h3_lifecycle: Vec<bool> = h3
        .aux_bridge
        .recorded_calls()
        .into_iter()
        .filter(|c| c.method == "companion.lifecycle")
        .filter_map(|c| c.params.get("companion_alive").and_then(|v| v.as_bool()))
        .collect();
    assert_eq!(
        h3_lifecycle.last(),
        Some(&false),
        "failed Action::RespawnOwned must emit companion_alive=false to aux_bridge: {h3_lifecycle:?}"
    );
    h3.supervisor.shutdown().await;
}

#[tokio::test]
async fn stale_toggle_rejection_refreshes_patch_revision_so_subsequent_retry_succeeds() {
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
            "demo.cas",
            1,
            PathBuf::from("/fake/bin/cas-ui"),
            "sha-cas".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;

    // Out-of-band edit to another plugin bumps profile-wide patch_revision from 5 -> 9.
    toggle_cb.state.lock().unwrap().revision = 9;

    // Companion sends stale expected_patch_revision = Some(5) -> fails closed, AND
    // Host refreshes snapshot.patch_revision to Some(9) so the next click succeeds!
    client.send(UiToHostMessage::TogglePlugin {
        enabled: false,
        expected_patch_revision: Some(5),
    });
    let refreshed_rev = match client
        .recv_until(Duration::from_secs(2), |m| {
            matches!(
                m,
                HostToUiMessage::LifecycleSnapshot(s) if s.enabled && s.standby_notice.is_some()
            )
        })
        .await
    {
        HostToUiMessage::LifecycleSnapshot(s) => s.patch_revision,
        _ => unreachable!(),
    };
    assert_eq!(
        refreshed_rev,
        Some(9),
        "stale toggle rejection must push refreshed live patch_revision in LifecycleSnapshot"
    );
    assert!(toggle_cb.state.lock().unwrap().enabled);

    // Retry with the refreshed revision from the rejection snapshot -> succeeds cleanly!
    client.send(UiToHostMessage::TogglePlugin {
        enabled: false,
        expected_patch_revision: refreshed_rev,
    });
    let standby = client
        .recv_until(Duration::from_secs(2), |m| {
            matches!(
                m,
                HostToUiMessage::LifecycleSnapshot(s) if !s.enabled && s.mode == HudMode::Standby
            )
        })
        .await;
    match standby {
        HostToUiMessage::LifecycleSnapshot(s) => assert_eq!(s.patch_revision, Some(10)),
        _ => unreachable!(),
    }
    assert!(!toggle_cb.state.lock().unwrap().enabled);

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn failed_immediate_replace_notifies_aux_and_disable_after_exhausted_restarts_frees_lease() {
    // Part A: Failed ImmediateReplace must emit companion.lifecycle { companion_alive: false }.
    let h1 = build_harness(SupervisorConfig {
        handshake_timeout: Duration::from_millis(200),
        ..fast_test_config()
    });
    h1.spawner.enqueue_behavior(SpawnBehavior::Normal);
    h1.spawner.enqueue_behavior(SpawnBehavior::BadNonceOnly);
    h1.supervisor
        .on_plugin_activated(
            "demo.swap",
            1,
            PathBuf::from("/fake/bin/swap-v1"),
            "sha-v1".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let _c1 = h1.spawner.next_client(Duration::from_secs(2)).await;

    let err = h1
        .supervisor
        .on_plugin_activated(
            "demo.swap",
            2,
            PathBuf::from("/fake/bin/swap-v2"),
            "sha-v2".into(),
            "en".into(),
        )
        .await
        .expect_err("bad-nonce V2 ImmediateReplace must fail");
    assert!(
        err.contains("companion_auth_failed"),
        "unexpected err: {err}"
    );
    // Part A: With Pre-Welcome Handoff, a bad-nonce V2 fails BEFORE V1 is torn down,
    // keeping V1 live and avoiding spurious companion_alive=false notifications.
    assert!(
        h1.supervisor.is_connected(),
        "V1 companion must stay connected when V2 fails Pre-Welcome Hello"
    );
    let lifecycle_calls: Vec<bool> = h1
        .aux_bridge
        .recorded_calls()
        .into_iter()
        .filter(|c| c.method == "companion.lifecycle")
        .filter_map(|c| c.params.get("companion_alive").and_then(|v| v.as_bool()))
        .collect();
    assert_eq!(
        lifecycle_calls.last(),
        Some(&true),
        "failed Pre-Welcome ImmediateReplace must keep V1 live without emitting companion_alive=false: {lifecycle_calls:?}"
    );
    h1.supervisor.shutdown().await;

    // Part B: Disabling after crash-restart budget exhaustion must release the singleton lease.
    let h2 = build_harness(SupervisorConfig {
        max_restarts: 1,
        restart_backoff: vec![Duration::from_millis(10)],
        ..fast_test_config()
    });
    h2.spawner.enqueue_behavior(SpawnBehavior::Normal);
    h2.spawner
        .enqueue_behavior(SpawnBehavior::CrashImmediatelyAfterHello);
    h2.supervisor
        .on_plugin_activated(
            "demo.dead",
            1,
            PathBuf::from("/fake/bin/dead-ui"),
            "sha-dead".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let c_dead = h2.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = c_dead.recv(Duration::from_secs(2)).await;
    c_dead.simulate_crash(139);
    let _respawn = h2.spawner.next_client(Duration::from_secs(2)).await;

    // Wait until restart budget is exhausted and companion_alive=false is emitted.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let exhausted = !h2.supervisor.is_connected()
            && h2.aux_bridge.recorded_calls().iter().any(|c| {
                c.method == "companion.lifecycle"
                    && c.params.get("companion_alive") == Some(&json!(false))
            });
        if exhausted {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Disabling dead plugin releases singleton lease so a second plugin can claim it!
    h2.supervisor.on_plugin_disabled("demo.dead").await;
    assert!(!h2.supervisor.has_active_lease());
    h2.supervisor
        .on_plugin_activated(
            "demo.next",
            1,
            PathBuf::from("/fake/bin/next-ui"),
            "sha-next".into(),
            "en".into(),
        )
        .await
        .expect("second plugin must claim singleton lease after dead plugin is disabled");
    h2.supervisor.shutdown().await;
}

#[tokio::test]
async fn host_consent_request_timeout_closes_prompt_and_releases_audio_mute_guard() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "demo.consent",
            1,
            PathBuf::from("/fake/bin/consent-ui"),
            "sha-consent".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;

    let principal = PrincipalContext::local_desktop();
    let scope = DesktopLeaseScope {
        plugin_id: "demo.consent".into(),
        generation: 1,
        lease_id: "demo.consent:1:0".into(),
    };

    // Request consent with timeout_ms=1000 (clamped minimum) and never send a verdict.
    let port_bg = Arc::clone(&h.port);
    let consent_task = tokio::spawn(async move {
        port_bg
            .consent_request(
                &principal,
                scope,
                DesktopConsentProposal {
                    request_hash: "sha256:timeout-test".into(),
                    title: "Hung Companion Approval".into(),
                    summary: "Must time out on Host side and release AudioMuteGuard".into(),
                    action_kind: "click".into(),
                    preview_image_base64: None,
                    requires_scroll: false,
                    timeout_ms: Some(1_000),
                },
            )
            .await
    });

    let open_id = match client
        .recv_until(Duration::from_secs(2), |m| {
            matches!(m, HostToUiMessage::ConsentPromptOpen { .. })
        })
        .await
    {
        HostToUiMessage::ConsentPromptOpen {
            request_id,
            timeout_ms,
            ..
        } => {
            assert_eq!(timeout_ms, 1_000);
            request_id
        }
        _ => unreachable!(),
    };
    assert!(
        h.consent.audio_muted(),
        "AudioMuteGuard must be active while consent prompt is open"
    );

    let close = client
        .recv_until(Duration::from_secs(3), |m| {
            matches!(m, HostToUiMessage::ConsentPromptClose { .. })
        })
        .await;
    assert_eq!(
        close,
        HostToUiMessage::ConsentPromptClose {
            request_id: open_id,
            reason: "timeout".into(),
        }
    );

    let verdict = tokio::time::timeout(Duration::from_secs(2), consent_task)
        .await
        .expect("consent_request must resolve after Host timeout")
        .unwrap()
        .unwrap();
    assert!(!verdict.approved);
    assert_eq!(verdict.reason.as_deref(), Some("timeout"));
    assert!(
        !h.consent.audio_muted(),
        "AudioMuteGuard must be released immediately after consent timeout"
    );

    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn hud_exclusion_registry_and_recording_clear_barrier_work_end_to_end() {
    let h = build_harness(fast_test_config());
    assert!(h.port.hud_exclusion().window_ids().is_empty());
    assert_eq!(
        h.port.hud_exclusion().capture_exclusion_mode(),
        CaptureExclusionMode::Unavailable
    );

    h.supervisor
        .on_plugin_activated(
            "demo.rec",
            1,
            PathBuf::from("/fake/bin/rec-ui"),
            "sha-rec".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;

    client.send(UiToHostMessage::WindowHandlesUpdated {
        handles: vec![
            NativeWindowHandle {
                role: WindowRole::Pill,
                native_id: 101,
                display_id: Some("d0".into()),
            },
            NativeWindowHandle {
                role: WindowRole::Canvas,
                native_id: 202,
                display_id: Some("d0".into()),
            },
            NativeWindowHandle {
                role: WindowRole::Approval,
                native_id: 101,
                display_id: Some("d0".into()),
            },
        ],
        capture_exclusion: CaptureExclusionMode::Composite,
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while h.port.hud_exclusion().window_ids() != vec![101, 202] {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        h.port.hud_exclusion().capture_exclusion_mode(),
        CaptureExclusionMode::Composite
    );

    let sup = Arc::clone(&h.supervisor);
    let clear_task = tokio::spawn(async move {
        sup.request_hud_clear_for_recording(Duration::from_secs(1))
            .await
    });
    let seq = match client
        .recv_until(Duration::from_secs(1), |m| {
            matches!(m, HostToUiMessage::HudClearForRecordingRequest { .. })
        })
        .await
    {
        HostToUiMessage::HudClearForRecordingRequest { seq } => seq,
        _ => unreachable!(),
    };
    client.send(UiToHostMessage::HudClearForRecordingAck { seq });
    clear_task.await.unwrap().unwrap();

    h.supervisor.shutdown().await;
    assert!(h.port.hud_exclusion().window_ids().is_empty());
}

#[test]
fn os_companion_command_strips_host_secrets_and_preserves_display_allowlist() {
    std::env::set_var("AGISTACK_IPC_SECRET", "super-secret-ipc-token");
    std::env::set_var("OPENAI_API_KEY", "sk-secret-key");
    let cmd = build_companion_command(PathBuf::from("/tmp/fake-companion").as_path());
    let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = cmd.as_std().get_envs().collect();
    for (k, _) in &envs {
        let key = k.to_string_lossy();
        assert!(COMPANION_ALLOWED_ENV_VARS.contains(&key.as_ref()));
        assert_ne!(key, "AGISTACK_IPC_SECRET");
        assert_ne!(key, "OPENAI_API_KEY");
    }
    std::env::remove_var("AGISTACK_IPC_SECRET");
    std::env::remove_var("OPENAI_API_KEY");
}
