use agistack_runtime::DesktopLeaseScope;
use serde_json::json;

use super::{ClaimPlaybackOutcome, FinishPlayOutcome};
use crate::consent::ConsentTokenRegistry;
use crate::port::audio::AudioStreamHub;

fn scope(plugin_id: &str, generation: u64, seq: u64) -> DesktopLeaseScope {
    DesktopLeaseScope {
        plugin_id: plugin_id.into(),
        generation,
        lease_id: format!("{plugin_id}:{generation}:{seq}"),
    }
}

#[test]
fn early_drain_before_first_chunk_response_releases_owner_for_other_plugins() {
    let hub = AudioStreamHub::new();
    let consent = ConsentTokenRegistry::new();
    let scope_a = scope("agistack.opensky", 1, 1);
    let scope_b = scope("agistack.other", 1, 1);

    let ClaimPlaybackOutcome::Claimed { epoch } = hub
        .claim_playback_owner(&scope_a, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };

    // Short first chunk finishes in Electron and emits drain notification BEFORE
    // capture.audio_play's RPC response is processed by finish_play_pcm_ok.
    let cleared_early = hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    }));
    assert!(
        !cleared_early,
        "cannot clear while play RPC is still in flight"
    );

    let finish = hub.finish_play_pcm_ok(&scope_a, epoch, Some(1), true);
    assert_eq!(finish, FinishPlayOutcome::Active);
    assert!(
        !hub.is_playback_active(),
        "reconciled early drain on first chunk must release playback ownership"
    );

    // Another plugin must immediately be able to claim playback.
    assert!(matches!(
        hub.claim_playback_owner(&scope_b, &consent, consent.audio_mute_epoch()),
        Ok(ClaimPlaybackOutcome::Claimed { .. })
    ));
}

#[test]
fn early_drain_on_established_generation_releases_owner_when_accepted_response_arrives() {
    let hub = AudioStreamHub::new();
    let consent = ConsentTokenRegistry::new();
    let scope_a1 = scope("agistack.opensky", 1, 1);
    let scope_a2 = scope("agistack.opensky", 1, 2);
    let scope_b = scope("agistack.other", 1, 1);

    // Chunk 1 establishes bridge_generation = Some(1).
    let ClaimPlaybackOutcome::Claimed { epoch } = hub
        .claim_playback_owner(&scope_a1, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a1, epoch, Some(1), true),
        FinishPlayOutcome::Active
    );
    assert!(hub.is_playback_active());

    // Chunk 2 claims same owner epoch; drain for gen 1 arrives before chunk 2 RPC resolves.
    let ClaimPlaybackOutcome::Claimed { epoch: epoch2 } = hub
        .claim_playback_owner(&scope_a2, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert_eq!(epoch, epoch2);
    assert!(!hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));

    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a2, epoch2, Some(1), true),
        FinishPlayOutcome::Active
    );
    assert!(
        !hub.is_playback_active(),
        "reconciled early drain on established generation must release playback ownership"
    );
    assert!(matches!(
        hub.claim_playback_owner(&scope_b, &consent, consent.audio_mute_epoch()),
        Ok(ClaimPlaybackOutcome::Claimed { .. })
    ));
}

#[test]
fn older_generation_drain_does_not_release_newer_accepted_generation() {
    let hub = AudioStreamHub::new();
    let consent = ConsentTokenRegistry::new();
    let scope_a1 = scope("agistack.opensky", 1, 1);
    let scope_a2 = scope("agistack.opensky", 1, 2);

    let ClaimPlaybackOutcome::Claimed { epoch } = hub
        .claim_playback_owner(&scope_a1, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a1, epoch, Some(1), true),
        FinishPlayOutcome::Active
    );

    // Chunk 2 starts; gen 1 drains while chunk 2 is in flight, then chunk 2 advances to gen 2.
    let ClaimPlaybackOutcome::Claimed { epoch: epoch2 } = hub
        .claim_playback_owner(&scope_a2, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert!(!hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));

    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a2, epoch2, Some(2), true),
        FinishPlayOutcome::Active
    );
    assert!(
        hub.is_playback_active(),
        "drain for gen 1 must not release owner that advanced to gen 2"
    );

    // Stale gen 1 notification after gen 2 is established must still be ignored.
    assert!(!hub.handle_playback_drained_notification(&json!({
        "generation": 1,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));
    assert!(hub.is_playback_active());

    // Matching gen 2 drain clears ownership.
    assert!(hub.handle_playback_drained_notification(&json!({
        "generation": 2,
        "plugin_id": "agistack.opensky",
        "lease_generation": 1,
    })));
    assert!(!hub.is_playback_active());
}

#[tokio::test]
async fn bridge_disconnect_clears_playback_owner_and_closes_mic_stream_across_reconnect() {
    use std::sync::Arc;
    use std::time::Duration;

    use agistack_runtime::{
        DesktopAudioOpenRequest, DesktopAudioRequest, PrincipalContext, ScopedDesktopPort,
    };
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use base64::Engine as _;
    use futures::{SinkExt, StreamExt};
    use serde_json::Value;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::Message;

    use crate::arbiter::DesktopHardwareArbiter;
    use crate::bridge_client::{SurfaceBridgeClient, SurfaceBridgeTransport};
    use crate::driver_fake::FakeDesktopDriver;
    use crate::port::DesktopControlPort;

    let token = "disconnect-audio-token".to_string();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_num = listener.local_addr().unwrap().port();
    let drop_session_1 = Arc::new(Notify::new());
    let drop_for_server = Arc::clone(&drop_session_1);
    let allow_session_2 = Arc::new(Notify::new());
    let allow_for_server = Arc::clone(&allow_session_2);

    let server_task = tokio::spawn(async move {
        // Session 1: accept audio_start + audio_play, then close socket abruptly without
        // sending epoch.bump or capture.audio_playback_drained.
        let (s1, _) = listener.accept().await.unwrap();
        let mut ws1 = tokio_tungstenite::accept_async(s1).await.unwrap();
        let mut handled_rpcs = 0usize;
        while handled_rpcs < 2 {
            let Some(Ok(Message::Text(text))) = ws1.next().await else {
                break;
            };
            let rpc: Value = serde_json::from_str(&text).unwrap();
            let method = rpc["method"].as_str().unwrap_or_default();
            let result = match method {
                "capture.audio_start" => json!({ "started": true }),
                "capture.audio_play" => json!({ "accepted": true, "generation": 1 }),
                _ => json!({ "ok": true }),
            };
            let reply = json!({ "jsonrpc": "2.0", "id": rpc["id"], "result": result });
            ws1.send(Message::Text(reply.to_string())).await.unwrap();
            handled_rpcs += 1;
        }
        drop_for_server.notified().await;
        let _ = ws1.close(None).await;
        drop(ws1);

        allow_for_server.notified().await;

        // Session 2: accept reconnect and reply to scope_b's audio_play + audio_start.
        let (s2, _) = listener.accept().await.unwrap();
        let mut ws2 = tokio_tungstenite::accept_async(s2).await.unwrap();
        while let Some(Ok(Message::Text(text))) = ws2.next().await {
            let rpc: Value = serde_json::from_str(&text).unwrap();
            let method = rpc["method"].as_str().unwrap_or_default();
            let result = match method {
                "capture.audio_play" => json!({ "accepted": true, "generation": 1 }),
                "capture.audio_start" => json!({ "started": true }),
                _ => json!({ "ok": true }),
            };
            let reply = json!({ "jsonrpc": "2.0", "id": rpc["id"], "result": result });
            if ws2.send(Message::Text(reply.to_string())).await.is_err() {
                break;
            }
        }
    });

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::default());
    let bridge = SurfaceBridgeClient::connect(port_num, token, Arc::clone(&arbiter))
        .await
        .unwrap();
    let bridge_trait: Arc<dyn SurfaceBridgeTransport> = bridge.clone();
    let port = DesktopControlPort::new(arbiter, consent, driver, bridge_trait);
    let principal = PrincipalContext::local_desktop();
    let scope_a = scope("agistack.opensky", 1, 1);
    let scope_b = scope("agistack.other", 1, 1);
    let pcm_b64 = BASE64_STANDARD.encode([1u8, 0, 2, 0, 3, 0, 4, 0]);

    // 1. Open mic stream and start playback for scope_a on session 1.
    let mut stream_a = port
        .open_audio_stream(
            &principal,
            scope_a.clone(),
            DesktopAudioOpenRequest {
                sample_rate_hz: 16_000,
                channels: 1,
                frame_ms: 20,
            },
        )
        .await
        .unwrap();
    let play_a = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: pcm_b64.clone(),
            },
        )
        .await
        .unwrap();
    assert!(
        play_a.ok,
        "session 1 playback must succeed: {:?}",
        play_a.error
    );

    let devices_before = port
        .audio_call(
            &principal,
            scope_a.clone(),
            DesktopAudioRequest::QueryDevices,
        )
        .await
        .unwrap();
    assert_eq!(devices_before.data["active_streams"], 1);
    assert_eq!(devices_before.data["playback_active"], true);

    // 2. Drop session 1 abruptly on the Electron bridge side.
    drop_session_1.notify_one();

    // Active mic stream channel must close promptly on disconnect.
    let next = tokio::time::timeout(Duration::from_secs(2), stream_a.next_frame())
        .await
        .expect("mic stream must close promptly when bridge disconnects");
    assert!(
        next.is_none(),
        "mic stream must return None after bridge disconnect"
    );

    // Wait briefly for pump state update, then assert host cleared audio ownership.
    let mut cleared = false;
    for _ in 0..40 {
        let devices = port
            .audio_call(
                &principal,
                scope_a.clone(),
                DesktopAudioRequest::QueryDevices,
            )
            .await
            .unwrap();
        if devices.data["active_streams"] == 0 && devices.data["playback_active"] == false {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        cleared,
        "bridge disconnect must clear both playback_active and active_streams"
    );

    // 3. Reconnect session 2; another plugin must be able to claim playback and mic capture.
    allow_session_2.notify_one();
    for _ in 0..80 {
        if bridge.is_connected() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(bridge.is_connected(), "bridge must reconnect to session 2");

    let play_b = port
        .audio_call(
            &principal,
            scope_b.clone(),
            DesktopAudioRequest::PlayPcm {
                sample_rate_hz: 24_000,
                channels: 1,
                pcm_le_base64: pcm_b64,
            },
        )
        .await
        .unwrap();
    assert!(
        play_b.ok,
        "another plugin must claim playback after bridge reconnect: {:?}",
        play_b.error
    );

    let mut stream_b = port
        .open_audio_stream(
            &principal,
            scope_b,
            DesktopAudioOpenRequest {
                sample_rate_hz: 16_000,
                channels: 1,
                frame_ms: 20,
            },
        )
        .await
        .expect("another plugin must open mic capture after bridge reconnect");
    stream_b.close().await.unwrap();

    bridge.shutdown().await;
    server_task.abort();
}

#[test]
fn stale_disconnect_notification_does_not_clobber_reconnected_owner() {
    use crate::bridge_client::{SurfaceBridgeNotification, BRIDGE_DISCONNECTED_METHOD};

    let hub = AudioStreamHub::new();
    let consent = ConsentTokenRegistry::new();
    let scope_a = scope("agistack.opensky", 1, 1);
    let scope_b = scope("agistack.other", 1, 1);

    let ClaimPlaybackOutcome::Claimed { epoch } = hub
        .claim_playback_owner(&scope_a, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected claim");
    };
    assert_eq!(
        hub.finish_play_pcm_ok(&scope_a, epoch, Some(1), true),
        FinishPlayOutcome::Active
    );
    assert!(hub.is_playback_active());

    // Fast reconnect synchronizes disconnect_epoch = 1 before pump dequeues notification.
    assert!(hub.sync_bridge_disconnect_epoch(1));
    assert!(!hub.is_playback_active());

    // New owner claims playback on the reconnected session.
    let ClaimPlaybackOutcome::Claimed { epoch: epoch_b } = hub
        .claim_playback_owner(&scope_b, &consent, consent.audio_mute_epoch())
        .unwrap()
    else {
        panic!("expected scope_b claim");
    };
    assert_eq!(
        hub.finish_play_pcm_ok(&scope_b, epoch_b, Some(1), true),
        FinishPlayOutcome::Active
    );
    assert!(hub.is_playback_active());

    // Delayed bridge.disconnected for epoch 1 arrives at the notification pump -> must be a no-op.
    let notif = SurfaceBridgeNotification {
        method: BRIDGE_DISCONNECTED_METHOD.to_string(),
        params: json!({
            "reason": "desktop surface bridge connection lost",
            "disconnect_epoch": 1,
        }),
    };
    let _ = hub.handle_bridge_notification(&consent, &notif);
    assert!(
        hub.is_playback_active(),
        "stale disconnect_epoch=1 notification must not clear reconnected scope_b owner"
    );

    // Subsequent disconnect_epoch = 2 DOES clear scope_b.
    let notif2 = SurfaceBridgeNotification {
        method: BRIDGE_DISCONNECTED_METHOD.to_string(),
        params: json!({
            "reason": "desktop surface bridge connection lost",
            "disconnect_epoch": 2,
        }),
    };
    let _ = hub.handle_bridge_notification(&consent, &notif2);
    assert!(!hub.is_playback_active());
}

#[tokio::test]
async fn open_audio_stream_stops_reconnected_capture_when_disconnect_occurs_during_start_or_replace(
) {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use agistack_runtime::{DesktopAudioOpenRequest, PrincipalContext, ScopedDesktopPort};
    use async_trait::async_trait;
    use serde_json::Value;
    use tokio::sync::broadcast;

    use crate::arbiter::DesktopHardwareArbiter;
    use crate::bridge_client::{SurfaceBridgeNotification, SurfaceBridgeTransport};
    use crate::driver_fake::FakeDesktopDriver;
    use crate::port::DesktopControlPort;

    struct ReconnectDuringRpcBridge {
        disconnect_epoch: AtomicU64,
        bump_on_method: &'static str,
        armed: AtomicBool,
        calls: StdMutex<Vec<(String, Value)>>,
        tx: broadcast::Sender<SurfaceBridgeNotification>,
    }

    impl ReconnectDuringRpcBridge {
        fn new(bump_on_method: &'static str) -> Self {
            Self {
                disconnect_epoch: AtomicU64::new(0),
                bump_on_method,
                armed: AtomicBool::new(false),
                calls: StdMutex::new(Vec::new()),
                tx: broadcast::channel(16).0,
            }
        }
    }

    #[async_trait]
    impl SurfaceBridgeTransport for ReconnectDuringRpcBridge {
        async fn request(
            &self,
            method: &str,
            _scope: Option<&DesktopLeaseScope>,
            params: Value,
        ) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_string(), params));
            if method == self.bump_on_method && self.armed.swap(false, Ordering::SeqCst) {
                self.disconnect_epoch.fetch_add(1, Ordering::SeqCst);
            }
            Ok(json!({ "ok": true }))
        }

        fn subscribe_notifications(&self) -> broadcast::Receiver<SurfaceBridgeNotification> {
            self.tx.subscribe()
        }

        fn is_connected(&self) -> bool {
            true
        }

        fn disconnect_epoch(&self) -> u64 {
            self.disconnect_epoch.load(Ordering::SeqCst)
        }
    }

    let principal = PrincipalContext::local_desktop();
    let req = DesktopAudioOpenRequest {
        sample_rate_hz: 16_000,
        channels: 1,
        frame_ms: 20,
    };

    // Case 1: Disconnect + reconnect happens during stop_audio_sessions_on_bridge(replaced).
    // Replacing stream must abort cleanly without leaving an unstopped capture.audio_start.
    let bridge1 = Arc::new(ReconnectDuringRpcBridge::new("capture.audio_stop"));
    let port1 = DesktopControlPort::new(
        Arc::new(DesktopHardwareArbiter::new()),
        Arc::new(ConsentTokenRegistry::new()),
        Arc::new(FakeDesktopDriver::default()),
        bridge1.clone(),
    );
    let _stream1 = port1
        .open_audio_stream(&principal, scope("agistack.opensky", 1, 1), req.clone())
        .await
        .unwrap();
    bridge1.calls.lock().unwrap().clear();
    bridge1.armed.store(true, Ordering::SeqCst);

    let err1 = port1
        .open_audio_stream(&principal, scope("agistack.opensky", 1, 2), req.clone())
        .await
        .err()
        .expect("replacement across disconnect must fail");
    assert!(err1.to_string().contains("disconnected"));
    let calls1 = bridge1.calls.lock().unwrap().clone();
    let started1 = calls1
        .iter()
        .filter(|(m, _)| m == "capture.audio_start")
        .count();
    assert_eq!(
        started1, 0,
        "must not invoke capture.audio_start after disconnect during replacement stop: {calls1:?}"
    );

    // Case 2: Disconnect + fast reconnect occurs right as capture.audio_start executes on
    // the new connection. Host must issue a session-ID-scoped capture.audio_stop before returning Err.
    let bridge2 = Arc::new(ReconnectDuringRpcBridge::new("capture.audio_start"));
    bridge2.armed.store(true, Ordering::SeqCst);
    let port2 = DesktopControlPort::new(
        Arc::new(DesktopHardwareArbiter::new()),
        Arc::new(ConsentTokenRegistry::new()),
        Arc::new(FakeDesktopDriver::default()),
        bridge2.clone(),
    );
    let err2 = port2
        .open_audio_stream(&principal, scope("agistack.opensky", 1, 1), req)
        .await
        .err()
        .expect("capture.audio_start across disconnect must fail");
    assert!(err2.to_string().contains("disconnected"));
    let calls2 = bridge2.calls.lock().unwrap().clone();
    let started_sid = calls2
        .iter()
        .find(|(m, _)| m == "capture.audio_start")
        .and_then(|(_, p)| p.get("session_id").and_then(Value::as_str))
        .expect("expected capture.audio_start call")
        .to_string();
    let stopped_matching = calls2.iter().any(|(m, p)| {
        m == "capture.audio_stop"
            && p.get("session_id").and_then(Value::as_str) == Some(started_sid.as_str())
    });
    assert!(
        stopped_matching,
        "must stop reconnected capture session {started_sid} before returning error: {calls2:?}"
    );
}
