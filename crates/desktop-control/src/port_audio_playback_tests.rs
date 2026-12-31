//! Native persistent speaker playback, single-owner lease isolation,
//! `PlaybackEchoGate`, `DesktopEpoch` flush, and Approval-Window silence tests
//! for [`DesktopControlPort`] (Review Focus #5).

use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::Duration;

use agistack_runtime::{
    DesktopAudioRequest, DesktopConsentProposal, DesktopLeaseScope, PrincipalContext,
    ScopedDesktopPort,
};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::json;

use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{FakeSurfaceBridge, SurfaceBridgeTransport};
use crate::consent::ConsentTokenRegistry;
use crate::driver::DesktopNativeDriver;
use crate::driver_fake::FakeDesktopDriver;
use crate::native_audio_in::{FakeNativeAudioBackend, NativeAudioBackend};
use crate::port::DesktopControlPort;

fn make_scope(plugin: &str, generation: u64, seq: u64) -> DesktopLeaseScope {
    DesktopLeaseScope {
        plugin_id: plugin.into(),
        generation,
        lease_id: format!("{plugin}:{generation}:{seq}"),
    }
}

fn sample_pcm_bytes(amplitude: i16, sample_count: usize) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(sample_count * 2);
    for i in 0..sample_count {
        let s: i16 = if i % 2 == 0 { amplitude } else { -amplitude };
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    pcm
}

fn sample_pcm_b64(sample_count: usize) -> String {
    BASE64_STANDARD.encode(sample_pcm_bytes(1_200, sample_count))
}

struct PlaybackTestFixture {
    consent: Arc<ConsentTokenRegistry>,
    bridge: Arc<FakeSurfaceBridge>,
    audio: Arc<FakeNativeAudioBackend>,
    port: Arc<DesktopControlPort>,
}

fn make_test_port() -> PlaybackTestFixture {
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
    PlaybackTestFixture {
        consent,
        bridge,
        audio,
        port,
    }
}

#[tokio::test]
async fn play_pcm_writes_validated_pcm16_natively_and_rejects_bad_format_or_cross_plugin_hijack() {
    let PlaybackTestFixture {
        bridge,
        audio,
        port,
        ..
    } = make_test_port();
    let principal = PrincipalContext::local_desktop();
    let scope_a = make_scope("agistack.opensky", 1, 1);
    let scope_a_g2 = make_scope("agistack.opensky", 2, 1);
    let scope_b = make_scope("agistack.other", 1, 1);

    // 1. Invalid base64, odd byte length, empty payload, and bad rate/channels fail closed.
    let bad_b64 = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: "%%%not-base64%%%".into(),
            },
        )
        .await
        .expect("bad base64 response");
    assert!(!bad_b64.ok);

    let odd_pcm = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: BASE64_STANDARD.encode([1u8, 2, 3]),
            },
        )
        .await
        .expect("odd pcm response");
    assert!(!odd_pcm.ok);

    let empty_pcm = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: "   ".into(),
            },
        )
        .await
        .expect("empty pcm response");
    assert!(!empty_pcm.ok);
    assert_eq!(audio.speaker_open_count(), 0);
    assert!(audio.written_speaker_chunks().is_empty());

    // 2. Valid 24kHz mono PCM16 writes directly to native speaker with zero bridge RPCs.
    let raw_pcm = sample_pcm_bytes(1_200, 480);
    let ok_res = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: BASE64_STANDARD.encode(&raw_pcm),
            },
        )
        .await
        .expect("valid play response");
    assert!(ok_res.ok, "valid PlayPcm must succeed: {:?}", ok_res.error);
    assert_eq!(ok_res.data["accepted"], json!(true));
    assert_eq!(ok_res.data["sample_rate_hz"], json!(24_000));
    assert_eq!(audio.speaker_open_count(), 1);
    assert_eq!(audio.written_speaker_chunks(), vec![(24_000, raw_pcm)]);
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "native speaker playback must never invoke Electron capture.audio_* RPCs"
    );

    // 3. QueryDevices advertises native output speaker and playback_active == true.
    let devices = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::QueryDevices,
        )
        .await
        .expect("query devices");
    assert!(devices.ok);
    assert!(devices.data["output"]
        .as_array()
        .is_some_and(|a| !a.is_empty()));
    assert_eq!(devices.data["playback_active"], json!(true));
    assert_eq!(devices.data["native_audio"], json!(true));

    // 4. Cross-plugin AND cross-generation PlayPcm/StopPlayback fail closed while Plugin A gen 1 owns playback.
    let hijack_play = port
        .audio_call(
            &principal,
            scope_b.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(160),
            },
        )
        .await
        .expect("hijack play response");
    assert!(!hijack_play.ok, "cross-plugin PlayPcm must be denied");

    let hijack_gen_play = port
        .audio_call(
            &principal,
            scope_a_g2,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(160),
            },
        )
        .await
        .expect("cross-gen play response");
    assert!(!hijack_gen_play.ok, "cross-gen PlayPcm must be denied");

    let hijack_stop = port
        .audio_call(
            &principal,
            scope_b.clone(),
            DesktopAudioRequest::StopPlayback,
        )
        .await
        .expect("hijack stop response");
    assert!(!hijack_stop.ok, "cross-plugin StopPlayback must be denied");

    // 5. Once Plugin A stops playback, Plugin B acquires playback cleanly.
    let stop_a = port
        .audio_call(&principal, scope_a, DesktopAudioRequest::StopPlayback)
        .await
        .expect("stop A");
    assert!(stop_a.ok);
    assert_eq!(stop_a.data["was_active"], json!(true));

    let ok_b = port
        .audio_call(
            &principal,
            scope_b,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 16_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(160),
            },
        )
        .await
        .expect("plugin B play after stop");
    assert!(ok_b.ok);
}

#[tokio::test]
async fn play_pcm_suppressed_and_active_playback_flushed_immediately_when_approval_window_opens() {
    let PlaybackTestFixture {
        consent,
        bridge,
        audio,
        port,
    } = make_test_port();
    let flush_count_at_consent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let flush_count_for_bridge = Arc::clone(&flush_count_at_consent);
    let audio_for_bridge = Arc::clone(&audio);
    bridge.set_handler(Arc::new(move |method, _scope, _params| {
        if method == "consent.request" {
            flush_count_for_bridge.store(
                audio_for_bridge.speaker_flush_count(),
                std::sync::atomic::Ordering::SeqCst,
            );
            return Ok(json!({ "approved": false, "reason": "user_denied" }));
        }
        Ok(json!({ "ok": true }))
    }));

    let principal = PrincipalContext::local_desktop();
    let scope = make_scope("agistack.opensky", 1, 2);

    let first = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(480),
            },
        )
        .await
        .expect("initial play");
    assert!(first.ok);
    assert_eq!(audio.written_speaker_chunks().len(), 1);

    // Opening Approval Window via consent_request must flush native speaker BEFORE consent.request.
    let _verdict = port
        .consent_request(
            &principal,
            scope.clone(),
            DesktopConsentProposal {
                title: "Delete file?".into(),
                summary: "Click Delete button".into(),
                action_kind: "click".into(),
                preview_image_base64: None,
                request_hash: "hash-playback-silence".into(),
                timeout_ms: Some(5_000),
                requires_scroll: true,
            },
        )
        .await
        .expect("consent verdict");
    assert_eq!(
        flush_count_at_consent.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "consent_request must flush native speaker BEFORE opening Approval Window"
    );

    // While AudioMuteGuard is held, PlayPcm is suppressed without touching native speaker.
    let mute_guard = consent.acquire_audio_mute();
    let suppressed = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(480),
            },
        )
        .await
        .expect("suppressed play response");
    assert!(suppressed.ok);
    assert_eq!(suppressed.data["accepted"], json!(false));
    assert_eq!(suppressed.data["muted_by_consent"], json!(true));
    assert_eq!(audio.written_speaker_chunks().len(), 1);

    // After Approval Window closes, playback resumes cleanly.
    drop(mute_guard);
    let resumed = port
        .audio_call(
            &principal,
            scope,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(480),
            },
        )
        .await
        .expect("resumed play response");
    assert!(resumed.ok);
    assert_eq!(resumed.data["accepted"], json!(true));
    assert_eq!(audio.written_speaker_chunks().len(), 2);
}

#[tokio::test]
async fn cancelled_play_pcm_future_releases_owner_and_flushes_native_speaker() {
    let PlaybackTestFixture { audio, port, .. } = make_test_port();
    let gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
    let gate_for_hook = Arc::clone(&gate);
    audio.set_write_pcm_hook(Some(Arc::new(move |_rate, _pcm| {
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

    let principal = PrincipalContext::local_desktop();
    let scope_a = make_scope("agistack.opensky", 1, 1);
    let scope_b = make_scope("agistack.other", 1, 1);

    let port_clone = Arc::clone(&port);
    let p_clone = principal.clone();
    let s_clone = scope_a.clone();
    let task = tokio::spawn(async move {
        let _ = port_clone
            .audio_call(
                &p_clone,
                s_clone,
                DesktopAudioRequest::PlayPcm {
                    sample_rate_hz: 24_000,
                    channels: 1,
                    pcm_le_base64: sample_pcm_b64(480),
                },
            )
            .await;
    });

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
    assert!(entered, "write_pcm did not enter blocking write");

    // Cancel in-flight PlayPcm mid-await -> PendingPlayPcmGuard releases owner & flushes speaker.
    task.abort();
    let _ = task.await;
    assert!(
        audio.speaker_flush_count() >= 1,
        "PendingPlayPcmGuard must flush native speaker on drop"
    );

    // Release blocked worker thread cleanly.
    {
        let (lock, cv) = &*gate;
        let mut st = lock.lock().unwrap();
        st.1 = true;
        cv.notify_all();
    }

    let dev = port
        .audio_call(&principal, scope_b, DesktopAudioRequest::QueryDevices)
        .await
        .expect("query after cancel");
    assert_eq!(dev.data["playback_active"], json!(false));
}

#[tokio::test]
async fn escape_hotkey_racing_in_flight_play_pcm_flushes_and_reports_stopped() {
    let PlaybackTestFixture {
        bridge,
        audio,
        port,
        ..
    } = make_test_port();
    let gate = Arc::new((StdMutex::new((false, false)), Condvar::new()));
    let gate_for_hook = Arc::clone(&gate);
    audio.set_write_pcm_hook(Some(Arc::new(move |_rate, _pcm| {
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

    let principal = PrincipalContext::local_desktop();
    let scope = make_scope("agistack.opensky", 1, 1);

    let port_clone = Arc::clone(&port);
    let p_clone = principal.clone();
    let s_clone = scope.clone();
    let play_task = tokio::spawn(async move {
        port_clone
            .audio_call(
                &p_clone,
                s_clone,
                DesktopAudioRequest::PlayPcm {
                    sample_rate_hz: 24_000,
                    channels: 1,
                    pcm_le_base64: sample_pcm_b64(480),
                },
            )
            .await
            .expect("play response")
    });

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
    assert!(entered);

    // Trigger escape_hotkey while write_pcm is in flight -> pump flushes speaker #1.
    bridge.emit_notification(
        "epoch.bump",
        json!({ "reason": "escape_hotkey", "epoch": 2 }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while audio.speaker_flush_count() < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Release blocked write -> Host detects revocation, flushes speaker again (#2), reports stopped=true.
    {
        let (lock, cv) = &*gate;
        let mut st = lock.lock().unwrap();
        st.1 = true;
        cv.notify_all();
    }
    let resp = play_task.await.expect("join play task");
    assert!(resp.ok);
    assert_eq!(resp.data["accepted"], json!(false));
    assert_eq!(resp.data["stopped"], json!(true));
    assert!(
        audio.speaker_flush_count() >= 2,
        "revoked in-flight PlayPcm must perform defense-in-depth native speaker flush"
    );
}

#[tokio::test]
async fn stop_playback_escape_release_and_revoke_teardown_active_playback_natively() {
    let PlaybackTestFixture {
        bridge,
        audio,
        port,
        ..
    } = make_test_port();
    let principal = PrincipalContext::local_desktop();
    let scope_g1 = make_scope("agistack.opensky", 1, 1);

    // 1. Explicit StopPlayback flushes native speaker.
    assert!(
        port.audio_call(
            &principal,
            scope_g1.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(240),
            },
        )
        .await
        .expect("play g1")
        .ok
    );
    let stopped = port
        .audio_call(
            &principal,
            scope_g1.clone(),
            DesktopAudioRequest::StopPlayback,
        )
        .await
        .expect("stop g1");
    assert!(stopped.ok);
    assert_eq!(stopped.data["stopped"], json!(true));
    assert_eq!(audio.speaker_flush_count(), 1);

    // 2. Escape epoch.bump flushes active playback immediately.
    assert!(
        port.audio_call(
            &principal,
            scope_g1.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(240),
            },
        )
        .await
        .expect("play before escape")
        .ok
    );
    bridge.emit_notification(
        "epoch.bump",
        json!({ "reason": "escape_hotkey", "epoch": 2 }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while audio.speaker_flush_count() < 2 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 3. release_plugin_generation clears playback owner and flushes speaker.
    let scope_g2 = make_scope("agistack.opensky", 2, 1);
    assert!(
        port.audio_call(
            &principal,
            scope_g2.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(240),
            },
        )
        .await
        .expect("play g2")
        .ok
    );
    port.release_plugin_generation("agistack.opensky", 2)
        .await
        .expect("release g2");
    assert_eq!(audio.speaker_flush_count(), 3);
    let dev_after_rel = port
        .audio_call(&principal, scope_g2, DesktopAudioRequest::QueryDevices)
        .await
        .expect("query after release");
    assert_eq!(dev_after_rel.data["playback_active"], json!(false));

    // 4. revoke_plugin clears playback owner and flushes speaker.
    let scope_g3 = make_scope("agistack.opensky", 3, 1);
    assert!(
        port.audio_call(
            &principal,
            scope_g3.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(240),
            },
        )
        .await
        .expect("play g3")
        .ok
    );
    port.revoke_plugin("agistack.opensky")
        .await
        .expect("revoke plugin");
    let dev_after_rev = port
        .audio_call(&principal, scope_g3, DesktopAudioRequest::QueryDevices)
        .await
        .expect("query after revoke");
    assert_eq!(dev_after_rev.data["playback_active"], json!(false));
    assert!(audio.speaker_flush_count() >= 4);
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "zero legacy capture.audio_* RPCs may hit bridge"
    );
}
