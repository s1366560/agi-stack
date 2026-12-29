//! Native Rust audio integration tests for [`DesktopControlPort`]:
//! - Hard Host `AudioMuteGuard` drop lock across open consent cards (both mic + playback).
//! - Persistent speaker stream reuse across back-to-back TTS chunks (zero teardown pops).
//! - Instant native speaker flush + `PlaybackEchoGate` release on `StopPlayback` and `DesktopEpoch` bump.

use std::sync::Arc;
use std::time::Duration;

use agistack_runtime::{
    DesktopAudioOpenRequest, DesktopAudioRequest, DesktopLeaseScope, PrincipalContext,
    ScopedDesktopPort,
};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::json;

use super::DesktopControlPort;
use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{FakeSurfaceBridge, SurfaceBridgeTransport};
use crate::consent::ConsentTokenRegistry;
use crate::driver::DesktopNativeDriver;
use crate::driver_fake::FakeDesktopDriver;
use crate::native_audio_fake::FakeNativeAudioBackend;
use crate::native_audio_in::NativeAudioBackend;
use crate::playback_echo::{AudioOutputTopology, AudioTopologyConfig};

fn make_scope(plugin: &str, generation: u64, seq: u64) -> DesktopLeaseScope {
    DesktopLeaseScope {
        plugin_id: plugin.into(),
        generation,
        lease_id: format!("{plugin}:{generation}:{seq}"),
    }
}

fn make_pcm16_bytes(amplitude: i16, samples: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples * 2);
    for i in 0..samples {
        let sample = if i % 2 == 0 { amplitude } else { -amplitude };
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

fn make_pcm16_b64(amplitude: i16, samples: usize) -> String {
    BASE64_STANDARD.encode(make_pcm16_bytes(amplitude, samples))
}

#[tokio::test]
async fn audio_mute_guard_drops_native_mic_and_playback_frames_across_open_consent() {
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
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>)
        .with_audio_topology(AudioTopologyConfig {
            topology: AudioOutputTopology::Headphones,
            ..AudioTopologyConfig::default()
        }),
    );

    let principal = PrincipalContext::local_desktop();
    let scope = make_scope("agistack.opensky", 1, 1);

    let mut stream = port
        .open_audio_stream(
            &principal,
            scope.clone(),
            DesktopAudioOpenRequest {
                sample_rate_hz: 16_000,
                channels: 1,
                frame_ms: 20,
            },
        )
        .await
        .expect("native mic stream must open");
    assert_eq!(audio.mic_open_count(), 1);
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "native audio must never invoke Electron capture.audio_* RPCs"
    );

    // Baseline playback + native mic frame before consent mute.
    let pcm_out = make_pcm16_bytes(6_000, 480);
    let play1 = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: BASE64_STANDARD.encode(&pcm_out),
            },
        )
        .await
        .expect("baseline PlayPcm");
    assert!(play1.ok);
    assert_eq!(audio.written_speaker_chunks().len(), 1);

    let pre_mic = make_pcm16_bytes(8_000, 320);
    assert!(audio.emit_mic_frame(pre_mic.clone()));
    let got_pre = tokio::time::timeout(Duration::from_secs(1), stream.next_frame())
        .await
        .expect("pre-consent mic frame timeout")
        .expect("pre-consent mic frame");
    assert_eq!(got_pre.pcm_le, pre_mic);

    // Engage hard AudioMuteGuard (open Approval Card) -> both mic AND playback drop!
    let mute_guard = consent.acquire_audio_mute();
    assert!(audio.emit_mic_frame(make_pcm16_bytes(14_000, 320)));
    assert!(
        tokio::time::timeout(Duration::from_millis(80), stream.next_frame())
            .await
            .is_err(),
        "native mic frame MUST be dropped while AudioMuteGuard is active"
    );

    let muted_play = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: BASE64_STANDARD.encode(&pcm_out),
            },
        )
        .await
        .expect("muted PlayPcm response");
    assert!(muted_play.ok);
    assert_eq!(muted_play.data["accepted"], json!(false));
    assert_eq!(muted_play.data["muted_by_consent"], json!(true));
    assert_eq!(
        audio.written_speaker_chunks().len(),
        1,
        "PlayPcm MUST NOT write to native speaker while AudioMuteGuard is active"
    );

    // Drop AudioMuteGuard -> native mic and playback resume cleanly.
    drop(mute_guard);
    let post_mic = make_pcm16_bytes(16_000, 320);
    assert!(audio.emit_mic_frame(post_mic.clone()));
    let got_post = tokio::time::timeout(Duration::from_secs(1), stream.next_frame())
        .await
        .expect("post-consent mic frame timeout")
        .expect("post-consent mic frame");
    assert_eq!(got_post.pcm_le, post_mic);

    let play2 = port
        .audio_call(
            &principal,
            scope,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: BASE64_STANDARD.encode(&pcm_out),
            },
        )
        .await
        .expect("resumed PlayPcm");
    assert!(play2.ok);
    assert_eq!(play2.data["accepted"], json!(true));
    assert_eq!(audio.written_speaker_chunks().len(), 2);

    stream.close().await.expect("close native mic stream");
    assert_eq!(audio.mic_stop_count(), 1);
}

#[tokio::test]
async fn stop_playback_and_epoch_bump_flush_speaker_buffer_and_release_echo_gate_immediately() {
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(FakeNativeAudioBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            Arc::clone(&arbiter),
            consent,
            driver as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>)
        .with_audio_topology(AudioTopologyConfig {
            topology: AudioOutputTopology::SharedSpeaker,
            tail_ms: 250,
            gate_rms_threshold: 0.015,
        }),
    );

    let principal = PrincipalContext::local_desktop();
    let scope = make_scope("agistack.opensky", 1, 1);
    let mut mic = port
        .open_audio_stream(
            &principal,
            scope.clone(),
            DesktopAudioOpenRequest {
                sample_rate_hz: 16_000,
                channels: 1,
                frame_ms: 20,
            },
        )
        .await
        .expect("open native mic");

    let loud_tts = make_pcm16_bytes(12_000, 4_800);
    let bleed_mic = make_pcm16_bytes(4_000, 320);

    // 1. Play loud TTS under SharedSpeaker -> echo gate suppresses mic speaker bleed.
    let p1 = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: BASE64_STANDARD.encode(&loud_tts),
            },
        )
        .await
        .expect("play 1");
    assert!(p1.ok);
    assert!(audio.emit_mic_frame(bleed_mic.clone()));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), mic.next_frame())
            .await
            .is_err(),
        "SharedSpeaker echo gate must suppress mic bleed during active TTS"
    );

    // 2. Explicit StopPlayback flushes native speaker AND releases echo gate immediately!
    let stop_resp = port
        .audio_call(&principal, scope.clone(), DesktopAudioRequest::StopPlayback)
        .await
        .expect("StopPlayback");
    assert!(stop_resp.ok);
    assert_eq!(audio.speaker_flush_count(), 1);
    assert!(audio.emit_mic_frame(bleed_mic.clone()));
    let after_stop = tokio::time::timeout(Duration::from_secs(1), mic.next_frame())
        .await
        .expect("mic must resume immediately after StopPlayback")
        .expect("mic stream open");
    assert_eq!(after_stop.pcm_le, bleed_mic);

    // 3. Play TTS again, then DesktopEpoch bump flushes speaker AND releases echo gate immediately!
    let p2 = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: BASE64_STANDARD.encode(&loud_tts),
            },
        )
        .await
        .expect("play 2");
    assert!(p2.ok);
    assert!(audio.emit_mic_frame(bleed_mic.clone()));
    assert!(
        tokio::time::timeout(Duration::from_millis(60), mic.next_frame())
            .await
            .is_err(),
        "echo gate must re-engage during second TTS chunk"
    );

    arbiter.bump_epoch();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while audio.speaker_flush_count() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "DesktopEpoch bump must flush native speaker buffer"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(audio.emit_mic_frame(bleed_mic.clone()));
    let after_epoch = tokio::time::timeout(Duration::from_secs(1), mic.next_frame())
        .await
        .expect("mic must resume immediately after DesktopEpoch bump")
        .expect("mic stream open");
    assert_eq!(after_epoch.pcm_le, bleed_mic);
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "zero legacy capture.audio_* RPCs may hit bridge"
    );
    mic.close().await.expect("close mic");
}

#[tokio::test]
async fn persistent_speaker_stream_reuses_handle_across_back_to_back_tts_chunks() {
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(FakeNativeAudioBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            arbiter,
            consent,
            driver as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>),
    );
    let principal = PrincipalContext::local_desktop();
    let scope = make_scope("agistack.opensky", 1, 1);

    for _ in 0..5 {
        let resp = port
            .audio_call(
                &principal,
                scope.clone(),
                DesktopAudioRequest::PlayPcm {
                    sample_rate_hz: 24_000,
                    channels: 1,
                    pcm_le_base64: make_pcm16_b64(1_200, 480),
                },
            )
            .await
            .expect("back-to-back PlayPcm");
        assert!(resp.ok, "PlayPcm failed: {:?}", resp.error);
        assert_eq!(resp.data["accepted"], json!(true));
    }

    assert_eq!(
        audio.speaker_open_count(),
        1,
        "persistent speaker handle must be opened once and reused across matching-rate TTS chunks"
    );
    assert_eq!(audio.written_speaker_chunks().len(), 5);

    // Changing sample rate cleanly reopens a persistent handle for the new rate.
    let rate_switch = port
        .audio_call(
            &principal,
            scope,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 16_000,
                channels: 1,
                pcm_le_base64: make_pcm16_b64(1_200, 320),
            },
        )
        .await
        .expect("rate switch PlayPcm");
    assert!(rate_switch.ok);
    assert_eq!(audio.speaker_open_count(), 2);
    assert_eq!(audio.written_speaker_chunks().len(), 6);
    assert!(
        !bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "zero legacy capture.audio_* RPCs may hit bridge"
    );
}

#[tokio::test]
async fn dispatch_inbound_pcm_frame_offloads_closed_handle_stop_off_callback_thread() {
    use std::sync::{Condvar, Mutex as StdMutex};
    use std::thread::ThreadId;

    use crate::native_audio_in::NativeMicHandle;

    struct RecordingThreadMicHandle {
        stopped_thread: Arc<(StdMutex<Option<ThreadId>>, Condvar)>,
    }

    impl NativeMicHandle for RecordingThreadMicHandle {
        fn stop(&self) {
            let (lock, cv) = &*self.stopped_thread;
            let mut guard = lock.lock().unwrap();
            *guard = Some(std::thread::current().id());
            cv.notify_all();
        }
    }

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let port = Arc::new(DesktopControlPort::new(
        arbiter,
        Arc::clone(&consent),
        driver as Arc<dyn DesktopNativeDriver>,
        bridge as Arc<dyn SurfaceBridgeTransport>,
    ));

    let scope = make_scope("agistack.opensky", 1, 1);
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let stale = port
        .audio
        .register_exclusive("mic-closed-race".into(), scope, tx)
        .expect("register exclusive");
    assert!(stale.is_empty());

    let stopped_thread = Arc::new((StdMutex::new(None::<ThreadId>), Condvar::new()));
    assert!(port.audio.attach_mic_handle(
        "mic-closed-race",
        Box::new(RecordingThreadMicHandle {
            stopped_thread: Arc::clone(&stopped_thread),
        }),
    ));

    // Close the receiver without removing from `AudioStreamHub` to force the
    // `TrySendError::Closed` branch inside `dispatch_inbound_pcm_frame`.
    drop(rx);

    let caller_tid = std::thread::current().id();
    let delivered = port.inject_inbound_audio_frame(
        Some("mic-closed-race"),
        16_000,
        make_pcm16_bytes(4_000, 320),
    );
    assert_eq!(delivered, 0);

    let (lock, cv) = &*stopped_thread;
    let guard = lock.lock().unwrap();
    let (guard, timeout) = cv
        .wait_timeout_while(guard, Duration::from_secs(2), |tid| tid.is_none())
        .unwrap();
    assert!(!timeout.timed_out(), "closed mic handle must be stopped");
    let stop_tid = guard.expect("stop thread id recorded");
    assert_ne!(
        stop_tid, caller_tid,
        "dispatch_inbound_pcm_frame MUST NOT invoke NativeMicHandle::stop synchronously on the callback thread"
    );
}

#[tokio::test]
async fn play_pcm_aborts_before_speaker_write_when_mute_or_epoch_trips_pre_write() {
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(FakeNativeAudioBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            Arc::clone(&arbiter),
            Arc::clone(&consent),
            driver as Arc<dyn DesktopNativeDriver>,
            bridge as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>),
    );
    let principal = PrincipalContext::local_desktop();
    let scope = make_scope("agistack.opensky", 1, 1);

    // 1. Approval Window (`AudioMuteGuard`) engages between claim_playback_owner and write_pcm.
    let held_guard: Arc<std::sync::Mutex<Option<crate::AudioMuteGuard>>> =
        Arc::new(std::sync::Mutex::new(None));
    let held_for_hook = Arc::clone(&held_guard);
    let consent_for_hook = Arc::clone(&consent);
    audio.set_open_speaker_hook(Some(Arc::new(move || {
        *held_for_hook.lock().unwrap() = Some(consent_for_hook.acquire_audio_mute());
    })));

    let resp_muted = port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: make_pcm16_b64(10_000, 480),
            },
        )
        .await
        .expect("pre-write mute PlayPcm");
    assert!(resp_muted.ok);
    assert_eq!(resp_muted.data["accepted"], json!(false));
    assert_eq!(resp_muted.data["muted_by_consent"], json!(true));
    assert!(
        audio.written_speaker_chunks().is_empty(),
        "pre-write AudioMuteGuard trip must abort BEFORE writing any PCM bytes to speaker"
    );
    assert!(
        !port
            .echo_gate()
            .should_gate_mic_frame(0.05, crate::playback_echo::monotonic_now_ms()),
        "aborted pre-write PlayPcm must not arm PlaybackEchoGate"
    );
    held_guard.lock().unwrap().take();

    // 2. DesktopEpoch bumps between claim_playback_owner and write_pcm (triggered on rate switch).
    let arbiter_for_hook = Arc::clone(&arbiter);
    audio.set_open_speaker_hook(Some(Arc::new(move || {
        arbiter_for_hook.bump_epoch();
    })));
    let resp_epoch = port
        .audio_call(
            &principal,
            scope,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 16_000,
                channels: 1,
                pcm_le_base64: make_pcm16_b64(10_000, 320),
            },
        )
        .await
        .expect("pre-write epoch bump PlayPcm");
    assert!(resp_epoch.ok);
    assert_eq!(resp_epoch.data["accepted"], json!(false));
    assert_eq!(resp_epoch.data["stopped"], json!(true));
    assert!(
        audio.written_speaker_chunks().is_empty(),
        "pre-write DesktopEpoch bump must abort BEFORE writing any PCM bytes to speaker"
    );
    assert!(
        !port
            .echo_gate()
            .should_gate_mic_frame(0.05, crate::playback_echo::monotonic_now_ms()),
        "aborted pre-write epoch-bump PlayPcm must not arm PlaybackEchoGate"
    );
    audio.set_open_speaker_hook(None);
}

#[tokio::test]
async fn playback_ownership_auto_releases_after_natural_tts_drain_for_second_plugin() {
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(FakeNativeAudioBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            arbiter,
            consent,
            driver as Arc<dyn DesktopNativeDriver>,
            bridge as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>)
        .with_audio_topology(AudioTopologyConfig {
            topology: AudioOutputTopology::SharedSpeaker,
            tail_ms: 25,
            gate_rms_threshold: 0.015,
        }),
    );
    let principal = PrincipalContext::local_desktop();
    let scope_a = make_scope("agistack.opensky", 1, 1);
    let scope_b = make_scope("agistack.other", 1, 1);

    // Plugin A plays a 20 ms chunk (480 samples @ 24 kHz) and never sends StopPlayback.
    let play_a = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: make_pcm16_b64(6_000, 480),
            },
        )
        .await
        .expect("plugin A PlayPcm");
    assert!(play_a.ok);
    assert_eq!(play_a.data["accepted"], json!(true));

    // Immediately while draining: playback_active == true and Plugin B is denied.
    let dev_active = port
        .audio_call(&principal, scope_a, DesktopAudioRequest::QueryDevices)
        .await
        .expect("query while active");
    assert_eq!(dev_active.data["playback_active"], json!(true));

    let denied_b = port
        .audio_call(
            &principal,
            scope_b.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: make_pcm16_b64(6_000, 480),
            },
        )
        .await
        .expect("plugin B denied while draining");
    assert!(
        !denied_b.ok,
        "Plugin B must be denied while Plugin A is still draining"
    );

    // Wait past 20 ms chunk duration + 25 ms tail with ZERO StopPlayback calls.
    tokio::time::sleep(Duration::from_millis(75)).await;

    let dev_drained = port
        .audio_call(
            &principal,
            scope_b.clone(),
            DesktopAudioRequest::QueryDevices,
        )
        .await
        .expect("query after natural drain");
    assert_eq!(
        dev_drained.data["playback_active"],
        json!(false),
        "playback ownership must auto-release once TTS chunk + tail naturally drain"
    );

    let ok_b = port
        .audio_call(
            &principal,
            scope_b,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: make_pcm16_b64(6_000, 480),
            },
        )
        .await
        .expect("plugin B PlayPcm after natural drain");
    assert!(
        ok_b.ok,
        "Plugin B must acquire playback cleanly after Plugin A naturally drains: {:?}",
        ok_b.error
    );
    assert_eq!(ok_b.data["accepted"], json!(true));
    assert_eq!(audio.written_speaker_chunks().len(), 2);
}

#[tokio::test]
async fn stale_epoch_flush_does_not_disrupt_active_newer_epoch_playback() {
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(FakeNativeAudioBackend::new());
    let port = Arc::new(
        DesktopControlPort::new(
            Arc::clone(&arbiter),
            consent,
            driver as Arc<dyn DesktopNativeDriver>,
            bridge as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_audio_backend(Arc::clone(&audio) as Arc<dyn NativeAudioBackend>)
        .with_audio_topology(AudioTopologyConfig {
            topology: AudioOutputTopology::SharedSpeaker,
            tail_ms: 250,
            gate_rms_threshold: 0.015,
        }),
    );

    // Advance arbiter to epoch 2 before starting playback.
    let e1 = arbiter.bump_epoch();
    let e2 = arbiter.bump_epoch();
    assert!(e1 < e2);

    let principal = PrincipalContext::local_desktop();
    let scope = make_scope("agistack.opensky", 1, 1);
    let play = port
        .audio_call(
            &principal,
            scope,
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: make_pcm16_b64(12_000, 4_800),
            },
        )
        .await
        .expect("epoch-2 PlayPcm");
    assert!(play.ok);
    assert_eq!(play.data["accepted"], json!(true));
    assert_eq!(audio.speaker_flush_count(), 0);
    assert!(port.audio.is_playback_active());
    assert!(port
        .echo_gate()
        .should_gate_mic_frame(0.05, crate::playback_echo::monotonic_now_ms()));

    // Out-of-order stale epoch-1 (and same epoch-2) flushes MUST leave epoch-2 playback intact.
    port.audio.flush_playback_for_epoch_change(e1);
    assert_eq!(
        audio.speaker_flush_count(),
        0,
        "stale epoch-1 flush must not flush active epoch-2 speaker"
    );
    assert!(
        port.audio.is_playback_active(),
        "stale epoch-1 flush must not clear active epoch-2 playback owner"
    );
    assert!(
        port.echo_gate()
            .should_gate_mic_frame(0.05, crate::playback_echo::monotonic_now_ms()),
        "stale epoch-1 flush must not release active epoch-2 PlaybackEchoGate"
    );

    port.audio.flush_playback_for_epoch_change(e2);
    assert_eq!(audio.speaker_flush_count(), 0);
    assert!(port.audio.is_playback_active());

    // Newer epoch-3 flush MUST clear owner, flush speaker, and release PlaybackEchoGate.
    let e3 = arbiter.bump_epoch();
    port.audio.flush_playback_for_epoch_change(e3);
    assert!(audio.speaker_flush_count() >= 1);
    assert!(!port.audio.is_playback_active());
    assert!(!port
        .echo_gate()
        .should_gate_mic_frame(0.05, crate::playback_echo::monotonic_now_ms()));
}
