//! Covering tests for native audio capture/playback alongside a supervised
//! native companion:
//! - Native mic frames flow directly through [`DesktopControlPort`] with zero
//!   Electron `capture.audio_*` RPCs while `capture.*` / `browser.*` aux
//!   notifications still flow through [`NativeSurfaceTransport`].
//! - Immediate native mic stop + persistent speaker flush + echo gate release
//!   on `PillStop`, `DoubleEscape`, and `companion_crashed`.

use std::path::PathBuf;
use std::time::Duration;

use agistack_desktop_surface_protocol::{EmergencyStopReason, UiToHostMessage};
use agistack_runtime::{
    DesktopAudioOpenRequest, DesktopAudioRequest, DesktopLeaseScope, PrincipalContext,
    ScopedDesktopPort,
};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde_json::json;

use super::support::{build_harness, fast_test_config};
use crate::bridge_client::SurfaceBridgeTransport;
use crate::companion_supervisor::SupervisorConfig;

fn sample_pcm_bytes(samples: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples * 2);
    for i in 0..samples {
        let s: i16 = if i % 2 == 0 { 4_000 } else { -4_000 };
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    bytes
}

fn sample_pcm_b64(samples: usize) -> String {
    BASE64_STANDARD.encode(sample_pcm_bytes(samples))
}

#[tokio::test]
async fn native_audio_and_aux_browser_notifications_flow_while_companion_holds_lease() {
    let h = build_harness(fast_test_config());
    h.supervisor
        .on_plugin_activated(
            "demo.audio",
            1,
            PathBuf::from("/fake/bin/audio-ui"),
            "sha-audio".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let client = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client.recv(Duration::from_secs(2)).await;
    assert!(h.supervisor.has_active_lease());

    let principal = PrincipalContext::local_desktop();
    let scope = DesktopLeaseScope {
        plugin_id: "demo.audio".into(),
        generation: 1,
        lease_id: "demo.audio:1:0".into(),
    };

    // 1. Open native mic stream via DesktopControlPort while companion holds lease.
    let mut stream = h
        .port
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
        .expect("open_audio_stream must succeed alongside active native companion");
    assert_eq!(h.audio.mic_open_count(), 1);
    assert!(
        !h.aux_bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "native audio must never invoke capture.audio_* on aux_bridge"
    );

    // Emit native mic frame and verify delivery into plugin DesktopAudioStream.
    assert!(h.audio.emit_mic_frame(sample_pcm_bytes(320)));
    let frame = tokio::time::timeout(Duration::from_secs(2), stream.next_frame())
        .await
        .expect("native mic frame timed out")
        .expect("audio frame must arrive");
    assert_eq!(frame.sample_rate_hz, 16_000);
    assert_eq!(frame.pcm_le.len(), 640);

    // 2. Verify aux capture.* (e.g. recording) and browser.* notifications still flow.
    let mut notif_rx = h.transport.subscribe_notifications();
    h.aux_bridge.emit_notification(
        "capture.recording_stopped",
        json!({ "plugin_id": "demo.audio", "recording_id": "rec-1" }),
    );
    h.aux_bridge.emit_notification(
        "browser.page_closed",
        json!({ "plugin_id": "demo.audio", "page_id": "p1" }),
    );

    let mut saw_capture = false;
    let mut saw_browser = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !(saw_capture && saw_browser) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "missing capture/browser notifications"
        );
        let n = tokio::time::timeout(remaining, notif_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if n.method == "capture.recording_stopped" {
            saw_capture = true;
        } else if n.method == "browser.page_closed" {
            saw_browser = true;
        }
    }

    drop(stream);
    assert_eq!(h.audio.mic_stop_count(), 1);
    h.supervisor.shutdown().await;
}

#[tokio::test]
async fn pill_stop_double_escape_and_companion_crash_stop_active_mic_and_audio_playback() {
    let h = build_harness(SupervisorConfig {
        max_restarts: 1,
        restart_backoff: vec![Duration::from_millis(10)],
        ..fast_test_config()
    });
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
    let client1 = h.spawner.next_client(Duration::from_secs(2)).await;
    let _welcome = client1.recv(Duration::from_secs(2)).await;

    let principal = PrincipalContext::local_desktop();
    let scope = DesktopLeaseScope {
        plugin_id: "demo.voice".into(),
        generation: 1,
        lease_id: "demo.voice:1:0".into(),
    };

    // 1. PillStop synchronously stops native mic capture AND flushes persistent speaker.
    let mut stream1 = h
        .port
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
        .expect("open mic stream 1");
    let play1 = h
        .port
        .audio_call(
            &principal,
            scope.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: sample_pcm_b64(240),
            },
        )
        .await
        .expect("play pcm 1");
    assert!(play1.ok);

    client1.send(UiToHostMessage::EmergencyStop {
        reason: EmergencyStopReason::PillStop,
    });

    let next_frame = tokio::time::timeout(Duration::from_secs(2), stream1.next_frame())
        .await
        .expect("stream1 must close on PillStop");
    assert!(next_frame.is_none());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while h.audio.mic_stop_count() < 1 || h.audio.speaker_flush_count() < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "PillStop must stop native mic & flush speaker"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 2. DoubleEscape stops native mic + flushes persistent speaker too.
    let mut stream2 = h
        .port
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
        .expect("open mic stream 2");
    assert!(
        h.port
            .audio_call(
                &principal,
                scope.clone(),
                DesktopAudioRequest::PlayPcm {
                    sample_rate_hz: 24_000,
                    channels: 1,
                    pcm_le_base64: sample_pcm_b64(240),
                },
            )
            .await
            .unwrap()
            .ok
    );
    let flushes_before = h.audio.speaker_flush_count();
    let mic_stops_before = h.audio.mic_stop_count();

    client1.send(UiToHostMessage::EmergencyStop {
        reason: EmergencyStopReason::DoubleEscape,
    });
    assert!(
        tokio::time::timeout(Duration::from_secs(2), stream2.next_frame())
            .await
            .expect("stream2 must close on DoubleEscape")
            .is_none()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while h.audio.speaker_flush_count() <= flushes_before
        || h.audio.mic_stop_count() <= mic_stops_before
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 3. Companion crash immediately stops native mic + flushes persistent speaker.
    let mut stream3 = h
        .port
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
        .expect("open mic stream 3");
    assert!(
        h.port
            .audio_call(
                &principal,
                scope.clone(),
                DesktopAudioRequest::PlayPcm {
                    sample_rate_hz: 24_000,
                    channels: 1,
                    pcm_le_base64: sample_pcm_b64(240),
                },
            )
            .await
            .unwrap()
            .ok
    );
    let flushes_before_crash = h.audio.speaker_flush_count();
    let mic_stops_before_crash = h.audio.mic_stop_count();

    client1.simulate_crash(139);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), stream3.next_frame())
            .await
            .expect("stream3 must close on companion crash")
            .is_none()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while h.audio.speaker_flush_count() <= flushes_before_crash
        || h.audio.mic_stop_count() <= mic_stops_before_crash
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        !h.aux_bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method.starts_with("capture.audio_")),
        "zero legacy capture.audio_* RPCs may hit aux_bridge"
    );

    let _client2 = h.spawner.next_client(Duration::from_secs(2)).await;
    h.supervisor.shutdown().await;
}
