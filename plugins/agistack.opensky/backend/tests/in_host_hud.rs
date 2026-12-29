#![cfg(feature = "in-host")]

#[path = "support/realtime_mock.rs"]
mod realtime_mock;
mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_desktop_control::{
    FakeDesktopAction, TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED, TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
};
use agistack_llm::realtime::{RealtimeClientFrame, RealtimeModelBroker, RealtimeServerEvent};
use agistack_opensky_contracts::OPENSKY_PLUGIN_ID;
use agistack_runtime::{
    EventEnvelope, PluginHttpBody, PrincipalContext, ZeroPrivilegePlugin,
    MAX_DESKTOP_HUD_TRANSCRIPT_CHARS,
};
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use realtime_mock::{
    make_pcm16_tone, setup_with_event_bridge, wait_for_bridge_calls, MockRealtimeBinderPlugin,
    MockRealtimeBroker,
};
use support::{
    call_route, make_control, parse_json, setup_opensky, solid_png_frame, MockAgentRuntime,
};

#[tokio::test]
async fn voice_loop_publishes_hud_transcript_and_audio_level_surface_requests() {
    let h = setup_opensky(None, &["llm:realtime"]).await;

    let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
    let outbound = Arc::new(Mutex::new(Vec::<RealtimeClientFrame>::new()));
    let closed = Arc::new(Mutex::new(false));
    let broker = Arc::new(MockRealtimeBroker::new(
        "google",
        "gemini-2.5-flash-live",
        Arc::clone(&outbound),
        inbound_rx,
        Arc::clone(&closed),
    ));
    h.kernel
        .mount_plugin(
            Arc::new(MockRealtimeBinderPlugin {
                provider: "google".into(),
                model: "gemini-2.5-flash-live".into(),
                broker: broker as Arc<dyn RealtimeModelBroker>,
            }),
            None,
            Some(vec!["llm:bind".into()]),
        )
        .await
        .expect("mount realtime binder");

    // Subscribe to SSE before starting voice to confirm SSE events remain intact alongside HUD RPCs.
    let sse_resp = call_route(&h.kernel, "GET", "/stream", None).await;
    assert_eq!(sse_resp.status, 200);
    let PluginHttpBody::Stream(mut sse_stream) = sse_resp.body else {
        panic!("expected SSE stream body");
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), sse_stream.next())
        .await
        .expect("initial SSE frame");

    let start_resp = call_route(
        &h.kernel,
        "POST",
        "/voice",
        Some(json!({ "action": "start" })),
    )
    .await;
    assert_eq!(start_resp.status, 200);

    // Voice start must publish HUD state indicating active listening.
    let hud_states = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_state", 1).await;
    assert!(
        hud_states.iter().any(|p| {
            p["mode"] == json!("listening")
                && p["voice_active"] == json!(true)
                && p["voice_muted"] == json!(false)
                && p["realtime_available"] == json!(true)
        }),
        "expected PublishHudState(listening, voice_active=true), got: {hud_states:?}"
    );
    assert_eq!(h.audio.mic_open_count(), 1);

    // Burst 5 native mic frames within a few milliseconds -> throttled to 1 PublishHudAudioLevel RPC.
    let pcm = make_pcm16_tone(12_000, 320);
    for _ in 0..5 {
        assert!(h.audio.emit_mic_frame(pcm.clone()));
    }

    let first_levels = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_audio_level", 1).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let burst_levels: Vec<Value> = h
        .bridge
        .recorded_calls()
        .into_iter()
        .filter(|c| c.method == "surface.publish_hud_audio_level")
        .map(|c| c.params)
        .collect();
    assert_eq!(
        burst_levels.len(),
        1,
        "rapid mic frames within <60ms must be throttled to 1 PublishHudAudioLevel, got: {burst_levels:?}"
    );
    let rms = first_levels[0]["rms"].as_f64().unwrap_or(0.0);
    assert!(
        rms > 0.0 && rms <= 1.0,
        "expected finite positive rms, got {rms}"
    );
    assert_eq!(first_levels[0]["muted"], json!(false));

    // After >= 90ms, a subsequent native mic frame emits a 2nd PublishHudAudioLevel.
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(h.audio.emit_mic_frame(pcm));
    let levels_after_window =
        wait_for_bridge_calls(&h.bridge, "surface.publish_hud_audio_level", 2).await;
    assert_eq!(levels_after_window.len(), 2);

    // Emit partial + final + >512 CJK char TranscriptDelta events, plus assistant transcript during AudioOut.
    let long_cjk = "\u{6d4b}".repeat(600);
    inbound_tx
        .send(Ok(RealtimeServerEvent::TranscriptDelta {
            text: "Export the report".into(),
            is_final: false,
        }))
        .unwrap();
    inbound_tx
        .send(Ok(RealtimeServerEvent::TranscriptDelta {
            text: "Export the report to PDF".into(),
            is_final: true,
        }))
        .unwrap();
    inbound_tx
        .send(Ok(RealtimeServerEvent::AudioOut {
            sample_rate_hz: 16_000,
            pcm_le: make_pcm16_tone(4_000, 160),
        }))
        .unwrap();
    inbound_tx
        .send(Ok(RealtimeServerEvent::TranscriptDelta {
            text: long_cjk,
            is_final: true,
        }))
        .unwrap();

    let transcripts = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_transcript", 3).await;
    let seq0 = transcripts[0]["seq"].as_u64().expect("seq 0");
    let seq1 = transcripts[1]["seq"].as_u64().expect("seq 1");
    let seq2 = transcripts[2]["seq"].as_u64().expect("seq 2");
    assert!(
        seq0 < seq1 && seq1 < seq2,
        "transcript seq must be strictly monotonic: {seq0}, {seq1}, {seq2}"
    );
    assert_eq!(transcripts[0]["speaker"], json!("user"));
    assert_eq!(transcripts[0]["text"], json!("Export the report"));
    assert_eq!(transcripts[0]["is_final"], json!(false));
    assert_eq!(transcripts[0]["clear"], json!(false));

    assert_eq!(transcripts[1]["text"], json!("Export the report to PDF"));
    assert_eq!(transcripts[1]["is_final"], json!(true));
    assert_eq!(transcripts[1]["clear"], json!(false));

    assert_eq!(transcripts[2]["speaker"], json!("assistant"));
    let truncated = transcripts[2]["text"].as_str().expect("truncated CJK text");
    assert_eq!(
        truncated.chars().count(),
        MAX_DESKTOP_HUD_TRANSCRIPT_CHARS,
        "oversized transcript must truncate cleanly to <= 512 Unicode scalar chars"
    );

    // Confirm SSE stream received both VoiceLevel and Transcript events alongside HUD RPCs.
    let mut saw_sse_level = false;
    let mut saw_sse_transcript = false;
    let sse_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while (!saw_sse_level || !saw_sse_transcript) && tokio::time::Instant::now() < sse_deadline {
        if let Ok(Some(Ok(bytes))) =
            tokio::time::timeout(Duration::from_millis(200), sse_stream.next()).await
        {
            let frame = String::from_utf8_lossy(&bytes);
            if frame.contains("\"kind\":\"voice_level\"") {
                saw_sse_level = true;
            }
            if frame.contains("\"kind\":\"transcript\"")
                && frame.contains("Export the report to PDF")
            {
                saw_sse_transcript = true;
            }
        }
    }
    assert!(
        saw_sse_level,
        "existing SSE voice_level stream must remain intact"
    );
    assert!(
        saw_sse_transcript,
        "existing SSE transcript stream must remain intact"
    );

    // Emergency Stop must publish idle HUD state AND clear transcript with monotonic seq.
    let stop_resp = call_route(&h.kernel, "POST", "/stop", None).await;
    assert_eq!(stop_resp.status, 200);

    let transcripts_after_stop =
        wait_for_bridge_calls(&h.bridge, "surface.publish_hud_transcript", 4).await;
    let clear_call = transcripts_after_stop
        .last()
        .expect("clear transcript call");
    assert_eq!(clear_call["clear"], json!(true));
    assert!(
        clear_call["seq"].as_u64().unwrap_or(0) > seq2,
        "emergency stop clear seq must stay monotonic"
    );

    let final_hud_state = h
        .bridge
        .recorded_calls()
        .into_iter()
        .filter(|c| c.method == "surface.publish_hud_state")
        .map(|c| c.params)
        .next_back()
        .expect("final PublishHudState");
    assert_eq!(final_hud_state["mode"], json!("idle"));
    assert_eq!(final_hud_state["voice_active"], json!(false));
    assert_eq!(final_hud_state["voice_muted"], json!(false));

    // Rebinding realtime model to unbound must push updated HUD state with realtime_available=false.
    let hud_count_before_rebind = h
        .bridge
        .recorded_calls()
        .iter()
        .filter(|c| c.method == "surface.publish_hud_state")
        .count();
    let rebind_env = EventEnvelope::new(
        "llm.realtime.rebound",
        "agistack.llm-router",
        &PrincipalContext::system(),
        json!({ "bound": false }),
    );
    h.kernel.events().publish(rebind_env).await;
    let states_after_rebind = wait_for_bridge_calls(
        &h.bridge,
        "surface.publish_hud_state",
        hud_count_before_rebind + 1,
    )
    .await;
    let rebind_state = states_after_rebind.last().expect("rebind PublishHudState");
    assert_eq!(rebind_state["realtime_available"], json!(false));
    assert_eq!(rebind_state["voice_active"], json!(false));
}

#[tokio::test]
async fn upstream_voice_control_event_starts_stops_and_reports_unconfigured_realtime_as_hud_note() {
    let h = setup_with_event_bridge(&["llm:realtime"]).await;

    // 1. Stale generation voice_control event must be ignored completely.
    let calls_before_stale = h.bridge.recorded_calls().len();
    let stale_env = EventEnvelope::new(
        TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
        "host",
        &PrincipalContext::local_desktop(),
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation + 999,
            "action": "toggle",
            "timestamp_ms": 1_700_000_000
        }),
    );
    h.kernel.events().publish(stale_env).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        h.bridge.recorded_calls().len(),
        calls_before_stale,
        "stale generation voice_control must produce zero surface calls"
    );

    // 2. Unbound realtime model: toggle must NOT start voice and MUST publish trouble HudNote.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "toggle",
            "timestamp_ms": 1_700_000_001
        }),
    );
    let notes = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_note", 1).await;
    assert!(
        notes.iter().any(|n| {
            n["kind"] == json!("trouble") && n["code"] == json!("realtime_not_configured")
        }),
        "unbound realtime toggle must publish trouble note with realtime_not_configured, got: {notes:?}"
    );
    let voice_status: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
    assert_eq!(voice_status["active"], json!(false));

    // 3. Bind realtime model -> toggle starts voice, mute/unmute/interrupt work, toggle stops voice.
    let (_inbound_tx, inbound_rx) = mpsc::unbounded_channel();
    let outbound = Arc::new(Mutex::new(Vec::<RealtimeClientFrame>::new()));
    let closed = Arc::new(Mutex::new(false));
    let broker = Arc::new(MockRealtimeBroker::new(
        "google",
        "gemini-2.5-flash-live",
        Arc::clone(&outbound),
        inbound_rx,
        Arc::clone(&closed),
    ));
    h.kernel
        .mount_plugin(
            Arc::new(MockRealtimeBinderPlugin {
                provider: "google".into(),
                model: "gemini-2.5-flash-live".into(),
                broker: broker as Arc<dyn RealtimeModelBroker>,
            }),
            None,
            Some(vec!["llm:bind".into()]),
        )
        .await
        .expect("mount realtime binder");

    // Toggle -> starts live voice.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "toggle",
            "timestamp_ms": 1_700_000_002
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let st: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
        if st["active"] == json!(true) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "toggle voice_control failed to start voice"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(h.audio.mic_open_count(), 1);

    // Mute -> soft-mutes audio stream and publishes voice_muted=true.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "mute",
            "timestamp_ms": 1_700_000_003
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let st: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
        if st["muted"] == json!(true) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "mute voice_control failed to set muted=true"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        h.bridge.recorded_calls().iter().any(|c| {
            c.method == "surface.publish_hud_state"
                && c.params["voice_active"] == json!(true)
                && c.params["voice_muted"] == json!(true)
        }),
        "mute must publish HUD state with voice_muted=true"
    );

    // Inbound native mic frame while muted must be dropped before reaching RealtimeSession.
    let audio_frames_before_mute = outbound
        .lock()
        .unwrap()
        .iter()
        .filter(|f| matches!(f, RealtimeClientFrame::AudioPcm16 { .. }))
        .count();
    assert!(h.audio.emit_mic_frame(make_pcm16_tone(10_000, 320)));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let audio_frames_during_mute = outbound
        .lock()
        .unwrap()
        .iter()
        .filter(|f| matches!(f, RealtimeClientFrame::AudioPcm16 { .. }))
        .count();
    assert_eq!(
        audio_frames_before_mute, audio_frames_during_mute,
        "soft-muted voice session must not forward mic frames to RealtimeSession"
    );

    // A separate, generation-bound click changes visual sharing without
    // changing either the voice connection or the microphone mute state.
    for (action, expected) in [("stop_sharing", "stopped"), ("start_sharing", "sharing")] {
        h.bridge.emit_notification(
            "surface.voice_control",
            json!({
                "plugin_id": OPENSKY_PLUGIN_ID, "generation": h.generation, "action": action
            }),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let status: Value = parse_json(&call_route(&h.kernel, "GET", "/status", None).await);
            if status["sharing"] == expected {
                assert_eq!(status["voice_active"], true);
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "missing {action}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // Unmute -> clears soft mute and publishes voice_muted=false.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "unmute",
            "timestamp_ms": 1_700_000_004
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let st: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
        if st["muted"] == json!(false) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "unmute voice_control failed to set muted=false"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Interrupt -> sends RealtimeClientFrame::Interrupt.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "interrupt",
            "timestamp_ms": 1_700_000_005
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if outbound
            .lock()
            .unwrap()
            .iter()
            .any(|f| matches!(f, RealtimeClientFrame::Interrupt))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "interrupt voice_control failed to send RealtimeClientFrame::Interrupt"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Toggle again -> stops live voice and publishes idle HUD state.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "toggle",
            "timestamp_ms": 1_700_000_006
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let st: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
        if st["active"] == json!(false) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "second toggle voice_control failed to stop voice"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        *closed.lock().unwrap(),
        "stopping via voice_control toggle must close RealtimeSession"
    );

    // Explicit start + stop actions also start and stop voice cleanly.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "start",
            "timestamp_ms": 1_700_000_007
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let st: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
        if st["active"] == json!(true) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "explicit start voice_control failed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "stop",
            "timestamp_ms": 1_700_000_008
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let st: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
        if st["active"] == json!(false) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "explicit stop voice_control failed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn upstream_prompt_submitted_event_executes_commands_and_ignores_stale_generation() {
    let h = setup_with_event_bridge(&["event:request:agent.command.send_message"]).await;
    h.driver.set_capture_frame(solid_png_frame(40, 80, 120));
    h.bridge.set_handler(Arc::new(|method, _, _| {
        if method == "consent.request" {
            return Ok(json!({ "approved": true }));
        }
        Ok(json!({ "ok": true }))
    }));
    let recorded_sends = Arc::new(Mutex::new(Vec::<Value>::new()));
    let agent = Arc::new(MockAgentRuntime {
        recorded_sends: Arc::clone(&recorded_sends),
    });
    let agent_grants = agent.manifest().permissions.required.clone();
    h.kernel
        .mount_plugin(agent, None, Some(agent_grants))
        .await
        .expect("mount mock agent runtime");

    // 1. Stale generation prompt_submitted must be ignored.
    let stale_env = EventEnvelope::new(
        TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED,
        "host",
        &PrincipalContext::local_desktop(),
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation + 42,
            "text": "/scroll 600",
            "reset_session": false,
            "timestamp_ms": 1_700_000_010
        }),
    );
    h.kernel.events().publish(stale_env).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        h.driver.recorded_actions().is_empty(),
        "stale generation prompt_submitted must not execute desktop actions"
    );

    // 2. Local protocol command submitted via prompt_submitted runs and publishes action note.
    h.bridge.emit_notification(
        "surface.prompt_submitted",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "text": "/scroll 600",
            "reset_session": false,
            "timestamp_ms": 1_700_000_011
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if h.driver
            .recorded_actions()
            .iter()
            .any(|a| matches!(a, FakeDesktopAction::MouseScroll { .. }))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "prompt_submitted '/scroll 600' did not execute MouseScroll"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let action_notes = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_note", 1).await;
    assert!(
        action_notes.iter().any(|n| n["kind"] == json!("action")),
        "local command submitted via prompt_submitted must publish action HUD note, got: {action_notes:?}"
    );

    // 3. Natural-language prompt with reset_session=true dispatches to agent runtime and publishes reply note.
    h.bridge.emit_notification(
        "surface.prompt_submitted",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "text": "Summarize the quarterly table",
            "reset_session": true,
            "timestamp_ms": 1_700_000_012
        }),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if !recorded_sends.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "prompt_submitted natural language prompt did not reach agent.command.send_message"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let send_payload = recorded_sends.lock().unwrap()[0].clone();
    assert_eq!(
        send_payload["message"],
        json!("Summarize the quarterly table")
    );
    let reply_notes = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_note", 2).await;
    assert!(
        reply_notes.iter().any(|n| {
            n["kind"] == json!("reply")
                && n["message"] == json!("Q4 revenue summary completed via desktop tool.")
        }),
        "agent turn completion must publish reply HUD note, got: {reply_notes:?}"
    );

    // 4. Pill Stop epoch bump runs emergency stop and clears HUD transcript.
    h.bridge.emit_notification(
        "epoch.bump",
        json!({
            "reason": "pill_stop",
            "epoch": 2,
            "plugin_id": OPENSKY_PLUGIN_ID,
        }),
    );
    let clear_calls = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_transcript", 1).await;
    assert!(
        clear_calls.iter().any(|c| c["clear"] == json!(true)),
        "pill_stop epoch bump must publish PublishHudTranscript(clear=true)"
    );
}

#[tokio::test]
async fn show_numbers_uses_single_overlay_batch_rpc() {
    let h = setup_opensky(None, &[]).await;
    h.driver.set_controls(vec![
        make_control("btn-1", "button", "Save", 80.0, 100.0),
        make_control("btn-2", "button", "Export", 240.0, 100.0),
        make_control("btn-3", "button", "Share", 400.0, 100.0),
        make_control("btn-4", "button", "Settings", 560.0, 100.0),
        make_control("btn-5", "button", "Close", 720.0, 100.0),
    ]);

    let calls_before = h.bridge.recorded_calls().len();
    let resp = call_route(
        &h.kernel,
        "POST",
        "/command",
        Some(json!({ "text": "/badges show" })),
    )
    .await;
    assert_eq!(resp.status, 200);

    let new_calls = &h.bridge.recorded_calls()[calls_before..];
    let overlay_marks: Vec<_> = new_calls
        .iter()
        .filter(|c| c.method == "surface.overlay_mark")
        .collect();
    let overlay_batches: Vec<_> = new_calls
        .iter()
        .filter(|c| c.method == "surface.overlay_batch")
        .collect();

    assert_eq!(
        overlay_marks.len(),
        0,
        "ShowNumbers must NOT emit sequential surface.overlay_mark RPCs"
    );
    assert_eq!(
        overlay_batches.len(),
        1,
        "ShowNumbers must emit exactly 1 surface.overlay_batch RPC, got: {overlay_batches:?}"
    );

    let primitives = overlay_batches[0].params["primitives"]
        .as_array()
        .expect("primitives array");
    assert_eq!(primitives.len(), 1);
    assert_eq!(primitives[0]["kind"], json!("badges"));
    assert_eq!(primitives[0]["duration_ms"], json!(20_000));
    let items = primitives[0]["items"].as_array().expect("badge items");
    assert_eq!(items.len(), 5);
    for (idx, item) in items.iter().enumerate() {
        assert_eq!(item["number"], json!((idx + 1) as u32));
    }
}
