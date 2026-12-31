//! Security and lifecycle tests for [`DesktopControlPort`] native Rust audio
//! capture streaming and the hard Host approval mute lock (Review Focus #2 & #5).

use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::Duration;

use agistack_runtime::{
    DesktopAudioOpenRequest, DesktopAudioRequest, DesktopConsentProposal, DesktopLeaseScope,
    PrincipalContext, ScopedDesktopPort,
};
use serde_json::json;
use tokio::sync::Notify;

use super::DesktopControlPort;
use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{FakeSurfaceBridge, SurfaceBridgeTransport};
use crate::consent::ConsentTokenRegistry;
use crate::driver::DesktopNativeDriver;
use crate::driver_fake::FakeDesktopDriver;
use crate::native_audio_in::{FakeNativeAudioBackend, NativeAudioBackend};

fn audio_scope(plugin_id: &str, generation: u64) -> DesktopLeaseScope {
    DesktopLeaseScope {
        plugin_id: plugin_id.into(),
        generation,
        lease_id: format!("{plugin_id}:{generation}:audio"),
    }
}

fn make_pcm16_frame(amplitude: i16, samples: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples * 2);
    for i in 0..samples {
        let sample = if i % 2 == 0 { amplitude } else { -amplitude };
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

fn make_test_port() -> (
    Arc<DesktopControlPort>,
    Arc<ConsentTokenRegistry>,
    Arc<FakeSurfaceBridge>,
    Arc<FakeNativeAudioBackend>,
) {
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(FakeNativeAudioBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            arbiter,
            Arc::clone(&consent),
            driver as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>),
    );
    (port, consent, bridge, audio)
}

fn mono_req(sample_rate_hz: u32) -> DesktopAudioOpenRequest {
    DesktopAudioOpenRequest {
        sample_rate_hz,
        channels: 1,
        frame_ms: 20,
    }
}

#[tokio::test]
async fn host_drops_all_mic_pcm_frames_while_approval_window_is_open() {
    struct BlockingConsentBridge {
        inner: Arc<FakeSurfaceBridge>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl SurfaceBridgeTransport for BlockingConsentBridge {
        async fn request(
            &self,
            method: &str,
            scope: Option<&DesktopLeaseScope>,
            params: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            if method == "consent.request" {
                self.entered.notify_one();
                self.release.notified().await;
                return Ok(json!({ "approved": true, "reason": "physical_click" }));
            }
            self.inner.request(method, scope, params).await
        }

        fn subscribe_notifications(
            &self,
        ) -> tokio::sync::broadcast::Receiver<crate::bridge_client::SurfaceBridgeNotification>
        {
            self.inner.subscribe_notifications()
        }

        fn is_connected(&self) -> bool {
            self.inner.is_connected()
        }
    }

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(FakeNativeAudioBackend::new());
    let consent_entered = Arc::new(Notify::new());
    let consent_release = Arc::new(Notify::new());

    let blocking_bridge = Arc::new(BlockingConsentBridge {
        inner: Arc::clone(&bridge),
        entered: Arc::clone(&consent_entered),
        release: Arc::clone(&consent_release),
    });

    let port = Arc::new(
        DesktopControlPort::new(
            Arc::clone(&arbiter),
            Arc::clone(&consent),
            Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&blocking_bridge) as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>),
    );

    let principal = PrincipalContext::local_desktop();
    let scope = audio_scope("agistack.opensky", 1);

    let mut stream = port
        .open_audio_stream(&principal, scope.clone(), mono_req(16_000))
        .await
        .expect("open_audio_stream must succeed");
    assert_eq!(audio.mic_open_count(), 1);
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "native audio capture must never invoke Electron capture.audio_* RPCs"
    );

    // Baseline: before Approval Window opens, inbound native mic frame is delivered cleanly.
    let pre_pcm = make_pcm16_frame(8_000, 320);
    assert!(audio.emit_mic_frame(pre_pcm.clone()));
    let pre_frame = tokio::time::timeout(Duration::from_secs(2), stream.next_frame())
        .await
        .expect("baseline audio frame timed out")
        .expect("audio stream unexpectedly closed");
    assert_eq!(pre_frame.sample_rate_hz, 16_000);
    assert_eq!(pre_frame.pcm_le, pre_pcm);
    assert!(pre_frame.rms > 0.1, "expected non-zero RMS for active tone");

    // Open Approval Window (consent_request holds AudioMuteGuard until resolved).
    let port_for_consent = Arc::clone(&port);
    let principal_for_consent = principal.clone();
    let scope_for_consent = scope.clone();
    let consent_task = tokio::spawn(async move {
        port_for_consent
            .consent_request(
                &principal_for_consent,
                scope_for_consent,
                DesktopConsentProposal {
                    title: "Delete file?".into(),
                    summary: "Click Delete button".into(),
                    action_kind: "click".into(),
                    preview_image_base64: None,
                    request_hash: "sha256:delete-1".into(),
                    timeout_ms: Some(24_000),
                    requires_scroll: true,
                },
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(2), consent_entered.notified())
        .await
        .expect("consent.request did not open Approval Window");
    assert!(
        port.consent_registry().audio_muted(),
        "Host MUST hold audio_muted() == true while Approval Window is open"
    );

    let mute_resp = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::QueryMuteState,
        )
        .await
        .expect("QueryMuteState must succeed");
    assert_eq!(mute_resp.data["muted"], json!(true));

    // Inject 10 native PCM16 frames while Approval Window is open -> ZERO delivered.
    for i in 0..10u16 {
        let pcm = make_pcm16_frame(12_000 + (i as i16) * 100, 320);
        assert!(audio.emit_mic_frame(pcm));
    }
    let maybe_leaked = tokio::time::timeout(Duration::from_millis(100), stream.next_frame()).await;
    assert!(
        maybe_leaked.is_err(),
        "SECURITY VIOLATION: mic PCM frame leaked while Approval Window was open: {maybe_leaked:?}"
    );

    // Resolve Approval Window -> AudioMuteGuard drops -> audio_muted() becomes false.
    consent_release.notify_one();
    let verdict = consent_task
        .await
        .expect("consent task panicked")
        .expect("consent_request returned error");
    assert!(verdict.approved);
    assert!(verdict.token.is_some());
    assert!(!port.consent_registry().audio_muted());

    // Next native mic frame delivers cleanly with ZERO stale muted frames ahead of it.
    let post_pcm = make_pcm16_frame(16_000, 320);
    assert!(audio.emit_mic_frame(post_pcm.clone()));
    let resumed = tokio::time::timeout(Duration::from_secs(2), stream.next_frame())
        .await
        .expect("resumed audio frame timed out after Approval Window closed")
        .expect("audio stream closed unexpectedly after approval");
    assert_eq!(resumed.sample_rate_hz, 16_000);
    assert_eq!(resumed.pcm_le, post_pcm);

    stream.close().await.expect("close audio stream");
    assert_eq!(
        audio.mic_stop_count(),
        1,
        "closing DesktopAudioStream must stop native mic handle"
    );
}

#[tokio::test]
async fn host_audio_soft_unmute_cannot_override_approval_lock_and_rejects_malformed_frames() {
    let (port, consent, _bridge, audio) = make_test_port();
    let principal = PrincipalContext::local_desktop();
    let scope = audio_scope("agistack.opensky", 1);

    let stereo_req = DesktopAudioOpenRequest {
        sample_rate_hz: 16_000,
        channels: 2,
        frame_ms: 20,
    };
    assert!(port
        .open_audio_stream(&principal, scope.clone(), stereo_req)
        .await
        .is_err());
    assert!(port
        .open_audio_stream(&principal, scope.clone(), mono_req(44_100))
        .await
        .is_err());
    assert_eq!(audio.mic_open_count(), 0);

    let mut stream = port
        .open_audio_stream(&principal, scope.clone(), mono_req(24_000))
        .await
        .expect("24kHz mono audio stream should open");

    let mute_guard = consent.acquire_audio_mute();
    let unmute_resp = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::SetMuted { muted: false },
        )
        .await
        .expect("SetMuted call should succeed");
    assert_eq!(unmute_resp.data["consent_muted"], json!(true));
    assert_eq!(unmute_resp.data["muted"], json!(true));
    assert_eq!(
        port.inject_inbound_audio_frame(None, 24_000, make_pcm16_frame(10_000, 480)),
        0,
        "plugin SetMuted(false) MUST NOT bypass active Host consent mute lock"
    );
    drop(mute_guard);

    // Malformed frames are rejected fail-closed.
    assert_eq!(port.inject_inbound_audio_frame(None, 24_000, vec![]), 0);
    assert_eq!(
        port.inject_inbound_audio_frame(None, 24_000, vec![1, 2, 3]),
        0
    );
    assert_eq!(
        port.inject_inbound_audio_frame(None, 96_000, make_pcm16_frame(1_000, 160)),
        0
    );
    assert_eq!(
        port.inject_inbound_audio_frame(None, 24_000, vec![0u8; 70 * 1024]),
        0
    );

    // Bounded channel backpressure caps cleanly at channel capacity (64).
    let mut delivered = 0usize;
    for _ in 0..100 {
        delivered += port.inject_inbound_audio_frame(None, 24_000, make_pcm16_frame(4_000, 480));
    }
    assert_eq!(delivered, 64);

    let first = tokio::time::timeout(Duration::from_secs(1), stream.next_frame())
        .await
        .expect("queued frame timeout")
        .expect("expected valid frame");
    assert_eq!(first.sample_rate_hz, 24_000);
    stream.close().await.expect("close stream");
}

#[tokio::test]
async fn host_audio_release_generation_stops_native_mic_and_escape_epoch_closes_stream() {
    let (port, _consent, bridge, audio) = make_test_port();
    let principal = PrincipalContext::local_desktop();
    let scope_g1 = audio_scope("agistack.opensky", 1);
    let scope_g2 = audio_scope("agistack.opensky", 2);

    let mut stream_g1 = port
        .open_audio_stream(&principal, scope_g1.clone(), mono_req(16_000))
        .await
        .expect("open g1 stream");
    assert_eq!(audio.mic_open_count(), 1);

    // Different generation cannot hijack g1's active stream.
    assert!(port
        .open_audio_stream(&principal, scope_g2.clone(), mono_req(16_000))
        .await
        .is_err());

    // Releasing generation 1 closes g1's stream and stops its native mic handle.
    port.release_plugin_generation("agistack.opensky", 1)
        .await
        .expect("release_plugin_generation must succeed");
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stream_g1.next_frame())
            .await
            .expect("g1 close timeout")
            .is_none()
    );
    assert_eq!(
        audio.mic_stop_count(),
        1,
        "release_plugin_generation must stop active native mic handle"
    );

    // Generation 2 opens cleanly.
    let mut stream_g2 = port
        .open_audio_stream(&principal, scope_g2.clone(), mono_req(16_000))
        .await
        .expect("open g2 stream after g1 release");
    assert_eq!(audio.mic_open_count(), 2);

    // `bar_focus` epoch bump must NOT kill active live voice stream g2.
    bridge.emit_notification("epoch.bump", json!({ "reason": "bar_focus", "epoch": 2 }));
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(audio.emit_mic_frame(make_pcm16_frame(6_000, 320)));
    let g2_frame = tokio::time::timeout(Duration::from_secs(1), stream_g2.next_frame())
        .await
        .expect("g2 frame timeout")
        .expect("g2 stream should remain open after bar_focus");
    assert_eq!(g2_frame.sample_rate_hz, 16_000);

    // `escape_hotkey` epoch bump MUST immediately stop native mic AND close stream g2.
    bridge.emit_notification(
        "epoch.bump",
        json!({ "reason": "escape_hotkey", "epoch": 3 }),
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stream_g2.next_frame())
            .await
            .expect("escape close timeout")
            .is_none()
    );
    assert_eq!(
        audio.mic_stop_count(),
        2,
        "escape_hotkey must immediately stop native mic handle"
    );
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "zero legacy capture.audio_* RPCs may hit bridge"
    );
}

#[tokio::test]
async fn host_purges_pre_buffered_pcm_frames_queued_before_approval_window_opened() {
    let (port, consent, _bridge, audio) = make_test_port();
    let principal = PrincipalContext::local_desktop();
    let mut stream = port
        .open_audio_stream(
            &principal,
            audio_scope("agistack.opensky", 1),
            mono_req(16_000),
        )
        .await
        .expect("open audio stream");

    for i in 0..3i16 {
        let stale = make_pcm16_frame(2_000 + i * 500, 320);
        assert!(audio.emit_mic_frame(stale));
    }

    let epoch_before = consent.audio_mute_epoch();
    let mute_guard = consent.acquire_audio_mute();
    assert!(consent.audio_mute_epoch() > epoch_before);
    drop(mute_guard);
    assert!(!consent.audio_muted());

    let fresh = make_pcm16_frame(22_000, 320);
    assert!(audio.emit_mic_frame(fresh.clone()));

    let next = tokio::time::timeout(Duration::from_secs(1), stream.next_frame())
        .await
        .expect("fresh frame timeout")
        .expect("stream unexpectedly closed");
    assert_eq!(next.pcm_le, fresh);
    stream.close().await.expect("close stream");
}

#[tokio::test]
async fn host_consent_request_drop_guard_cancels_approval_window_and_holds_mute_until_closed() {
    struct CancelTrackingBridge {
        consent_entered: Arc<Notify>,
        cancel_entered: Arc<Notify>,
        cancel_release: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl SurfaceBridgeTransport for CancelTrackingBridge {
        async fn request(
            &self,
            method: &str,
            _scope: Option<&DesktopLeaseScope>,
            _params: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            match method {
                "consent.request" => {
                    self.consent_entered.notify_one();
                    std::future::pending::<Result<serde_json::Value, String>>().await
                }
                "consent.cancel" => {
                    self.cancel_entered.notify_one();
                    self.cancel_release.notified().await;
                    Ok(json!({ "cancelled": true }))
                }
                _ => Ok(json!({ "ok": true })),
            }
        }

        fn subscribe_notifications(
            &self,
        ) -> tokio::sync::broadcast::Receiver<crate::bridge_client::SurfaceBridgeNotification>
        {
            tokio::sync::broadcast::channel(8).1
        }

        fn is_connected(&self) -> bool {
            true
        }
    }

    let consent_entered = Arc::new(Notify::new());
    let cancel_entered = Arc::new(Notify::new());
    let cancel_release = Arc::new(Notify::new());
    let bridge = Arc::new(CancelTrackingBridge {
        consent_entered: Arc::clone(&consent_entered),
        cancel_entered: Arc::clone(&cancel_entered),
        cancel_release: Arc::clone(&cancel_release),
    });

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let port = Arc::new(
        DesktopControlPort::new(
            arbiter,
            Arc::clone(&consent),
            driver as Arc<dyn DesktopNativeDriver>,
            bridge as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::new(FakeNativeAudioBackend::new())),
    );

    let port_for_task = Arc::clone(&port);
    let task = tokio::spawn(async move {
        let _ = port_for_task
            .consent_request(
                &PrincipalContext::local_desktop(),
                audio_scope("agistack.opensky", 1),
                DesktopConsentProposal {
                    title: "Confirm delete".into(),
                    summary: "Delete item".into(),
                    action_kind: "click".into(),
                    preview_image_base64: None,
                    request_hash: "sha256:cancel-drop".into(),
                    timeout_ms: Some(24_000),
                    requires_scroll: true,
                },
            )
            .await;
    });

    tokio::time::timeout(Duration::from_secs(2), consent_entered.notified())
        .await
        .expect("consent.request did not start");
    assert!(consent.audio_muted());

    task.abort();
    let _ = task.await;

    tokio::time::timeout(Duration::from_secs(2), cancel_entered.notified())
        .await
        .expect("ConsentCancelGuard must dispatch consent.cancel when dropped mid-await");
    assert!(consent.audio_muted());

    cancel_release.notify_one();
    for _ in 0..40 {
        if !consent.audio_muted() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(!consent.audio_muted());
}

#[tokio::test]
async fn host_audio_enforces_cross_plugin_exclusivity_per_plugin_soft_mute_and_same_owner_replace()
{
    let (port, _consent, _bridge, audio) = make_test_port();
    let principal = PrincipalContext::local_desktop();
    let scope_a = audio_scope("agistack.opensky", 1);
    let scope_b = audio_scope("agistack.other", 1);

    let mut stream_a1 = port
        .open_audio_stream(&principal, scope_a.clone(), mono_req(16_000))
        .await
        .expect("plugin A open stream");
    assert_eq!(audio.mic_open_count(), 1);

    // 1. Cross-plugin hijack is rejected fail-closed.
    assert!(port
        .open_audio_stream(&principal, scope_b.clone(), mono_req(16_000))
        .await
        .is_err());

    // 2. Plugin B SetMuted(true) MUST NOT mute Plugin A's audio stream.
    let mute_b = port
        .audio_call(
            &principal,
            scope_b.clone(),
            DesktopAudioRequest::SetMuted { muted: true },
        )
        .await
        .expect("plugin B SetMuted");
    assert_eq!(mute_b.data["soft_muted"], json!(true));
    let query_a = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::QueryMuteState,
        )
        .await
        .expect("plugin A QueryMuteState");
    assert_eq!(query_a.data["soft_muted"], json!(false));

    // Valid native mic frame IS delivered despite plugin B soft mute.
    let valid_pcm = make_pcm16_frame(9_000, 320);
    assert!(audio.emit_mic_frame(valid_pcm.clone()));
    let got = tokio::time::timeout(Duration::from_secs(1), stream_a1.next_frame())
        .await
        .expect("plugin A valid frame timeout")
        .expect("plugin A stream unexpectedly closed");
    assert_eq!(got.pcm_le, valid_pcm);

    // 3. Same-owner replacement cleanly stops prior native mic handle and opens stream_a2.
    let mut stream_a2 = port
        .open_audio_stream(&principal, scope_a.clone(), mono_req(24_000))
        .await
        .expect("same-owner replacement must succeed");
    assert_eq!(audio.mic_stop_count(), 1);
    assert_eq!(audio.mic_open_count(), 2);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), stream_a1.next_frame())
            .await
            .expect("replaced stream close timeout")
            .is_none()
    );
    stream_a2.close().await.expect("close stream_a2");
    assert_eq!(audio.mic_stop_count(), 2);
}

#[tokio::test]
async fn host_audio_open_drop_mid_await_cleans_up_hub_and_stops_late_native_mic_handle() {
    let (port, _consent, _bridge, audio) = make_test_port();
    let gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
    let gate_for_hook = Arc::clone(&gate);
    audio.set_open_mic_hook(Some(Arc::new(move || {
        let (lock, cv) = &*gate_for_hook;
        let mut st = lock.lock().unwrap();
        if !st.0 {
            st.0 = true;
            cv.notify_all();
            while !st.1 {
                st = cv.wait(st).unwrap();
            }
        }
    })));

    let port_task = Arc::clone(&port);
    let task = tokio::spawn(async move {
        let _ = port_task
            .open_audio_stream(
                &PrincipalContext::local_desktop(),
                audio_scope("agistack.opensky", 1),
                mono_req(16_000),
            )
            .await;
    });

    // Wait until blocking open_mic entered.
    let entered = tokio::task::spawn_blocking({
        let gate = Arc::clone(&gate);
        move || {
            let (lock, cv) = &*gate;
            let mut st = lock.lock().unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !st.0 {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    return false;
                }
                let (next, _) = cv.wait_timeout(st, rem).unwrap();
                st = next;
            }
            true
        }
    })
    .await
    .unwrap();
    assert!(entered, "native open_mic did not enter blocking open");

    // Abort future mid-await: PendingAudioStartGuard clears hub registration immediately.
    task.abort();
    let _ = task.await;

    // Release blocked open_mic: late handle MUST be stopped automatically (zero leak!).
    {
        let (lock, cv) = &*gate;
        let mut st = lock.lock().unwrap();
        st.1 = true;
        cv.notify_all();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while audio.mic_stop_count() < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "cancelled open_mic must stop its late native handle"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Another plugin can now open audio cleanly.
    audio.set_open_mic_hook(None);
    let mut next = port
        .open_audio_stream(
            &PrincipalContext::local_desktop(),
            audio_scope("agistack.other", 1),
            mono_req(16_000),
        )
        .await
        .expect("another plugin must open audio cleanly after cancelled start");
    next.close().await.expect("close next stream");
}

#[test]
fn stopped_microphone_precedes_eof_on_emergency_and_lease_release() {
    use crate::native_audio_in::NativeMicHandle;
    use agistack_runtime::DesktopAudioFrame;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::mpsc;

    struct CheckStop {
        sender: mpsc::WeakSender<(u64, DesktopAudioFrame)>,
        stopped: Arc<AtomicBool>,
    }
    impl NativeMicHandle for CheckStop {
        fn stop(&self) {
            assert!(
                self.sender.upgrade().is_some(),
                "native stop must complete before the last sender is dropped"
            );
            assert!(!self.stopped.swap(true, Ordering::SeqCst));
        }
    }

    let (port, _, _, _) = make_test_port();
    for reason in ["emergency", "generation", "plugin", "replace", "close"] {
        let (tx, rx) = mpsc::channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let handle = CheckStop {
            sender: tx.downgrade(),
            stopped: Arc::clone(&stopped),
        };
        let scope = audio_scope("agistack.opensky", 1);
        assert!(port
            .audio
            .register_exclusive(reason.into(), scope, tx)
            .unwrap()
            .is_empty());
        assert!(port.audio.attach_mic_handle(reason, Box::new(handle)));
        match reason {
            "emergency" => port.audio.emergency_stop_audio(None),
            "generation" => port.audio.stop_mic_generation("agistack.opensky", 1),
            "plugin" => port.audio.stop_mic_plugin("agistack.opensky"),
            "replace" => {
                let (next_tx, _next_rx) = mpsc::channel(1);
                let replaced = port
                    .audio
                    .register_exclusive("next".into(), audio_scope("agistack.opensky", 1), next_tx)
                    .unwrap();
                assert_eq!(replaced.len(), 1);
                for stream in replaced {
                    stream.stop();
                }
                assert!(port.audio.remove_and_stop("next"));
            }
            _ => assert!(port.audio.remove_and_stop(reason)),
        }
        assert!(
            stopped.load(Ordering::SeqCst),
            "{reason} did not stop the mic"
        );
        assert!(rx.is_closed(), "{reason} did not close the stopped stream");
    }
}
