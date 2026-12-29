#![cfg(feature = "in-host")]

#[path = "support/realtime_mock.rs"]
mod realtime_mock;
mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agistack_desktop_control::{
    FakeDesktopAction, TOPIC_DESKTOP_EPOCH_BUMPED, TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED,
    TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
};
use agistack_llm::realtime::{
    LlmError, LlmResult, RealtimeClientFrame, RealtimeModelBroker, RealtimeSession,
    RealtimeSessionConfig,
};
use agistack_opensky_contracts::OPENSKY_PLUGIN_ID;
use agistack_runtime::{EventEnvelope, PrincipalContext, ZeroPrivilegePlugin};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};

use realtime_mock::{
    make_pcm16_tone, setup_with_event_bridge, wait_for_bridge_calls, MockRealtimeBinderPlugin,
    MockRealtimeBroker,
};
use support::{call_route, parse_json, solid_png_frame, MockAgentRuntime};

struct CountingRealtimeBroker {
    open_calls: Arc<AtomicUsize>,
    inner: MockRealtimeBroker,
}

#[async_trait]
impl RealtimeModelBroker for CountingRealtimeBroker {
    fn provider(&self) -> &str {
        self.inner.provider()
    }

    fn model(&self) -> &str {
        self.inner.model()
    }

    async fn open_session(
        &self,
        req: RealtimeSessionConfig,
    ) -> LlmResult<Box<dyn RealtimeSession>> {
        self.open_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.open_session(req).await
    }
}

struct BlockingThenFailingBroker {
    open_calls: Arc<AtomicUsize>,
    first_entered: Arc<Notify>,
}

#[async_trait]
impl RealtimeModelBroker for BlockingThenFailingBroker {
    fn provider(&self) -> &str {
        "google"
    }

    fn model(&self) -> &str {
        "gemini-2.5-flash-live"
    }

    async fn open_session(
        &self,
        _req: RealtimeSessionConfig,
    ) -> LlmResult<Box<dyn RealtimeSession>> {
        let call = self.open_calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            self.first_entered.notify_one();
            std::future::pending::<LlmResult<Box<dyn RealtimeSession>>>().await
        } else {
            Err(LlmError::Llm("simulated realtime outage".into()))
        }
    }
}

#[tokio::test]
async fn pre_spawn_stop_and_emergency_stop_abort_queued_voice_start_without_trouble_toast() {
    let h = setup_with_event_bridge(&["llm:realtime"]).await;
    let open_calls = Arc::new(AtomicUsize::new(0));
    let (_tx, rx) = mpsc::unbounded_channel();
    let broker = Arc::new(CountingRealtimeBroker {
        open_calls: Arc::clone(&open_calls),
        inner: MockRealtimeBroker::new(
            "google",
            "gemini-2.5-flash-live",
            Arc::new(Mutex::new(Vec::new())),
            rx,
            Arc::new(Mutex::new(false)),
        ),
    });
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
        .expect("mount counting realtime binder");

    let local = PrincipalContext::local_desktop();
    let start_env = || {
        EventEnvelope::new(
            TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
            "host",
            &local,
            json!({
                "plugin_id": OPENSKY_PLUGIN_ID,
                "generation": h.generation,
                "action": "start",
                "timestamp_ms": 1_700_000_100
            }),
        )
    };

    // Case A: voice_control(start) queued on current_thread, then voice_control(stop) runs first.
    let stop_env = EventEnvelope::new(
        TOPIC_DESKTOP_SURFACE_VOICE_CONTROL,
        "host",
        &local,
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "stop",
            "timestamp_ms": 1_700_000_101
        }),
    );
    h.kernel.events().publish(start_env()).await;
    h.kernel.events().publish(stop_env).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        open_calls.load(Ordering::SeqCst),
        0,
        "pre-spawn stop must prevent queued voice start from opening a realtime session"
    );

    // Case B: voice_control(start) queued, then desktop.epoch.bumped(pill_stop) runs before it.
    let pill_stop_env = EventEnvelope::new(
        TOPIC_DESKTOP_EPOCH_BUMPED,
        "host",
        &local,
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "reason": "pill_stop",
            "epoch": 2
        }),
    );
    h.kernel.events().publish(start_env()).await;
    h.kernel.events().publish(pill_stop_env).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        open_calls.load(Ordering::SeqCst),
        0,
        "pre-spawn emergency stop must prevent queued voice start from opening a realtime session"
    );

    // Case C: voice_control(start) queued, then llm.realtime.rebound runs before it.
    let rebind_env = EventEnvelope::new(
        "llm.realtime.rebound",
        "agistack.llm-router",
        &PrincipalContext::system(),
        json!({ "bound": false }),
    );
    h.kernel.events().publish(start_env()).await;
    h.kernel.events().publish(rebind_env).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert_eq!(
        open_calls.load(Ordering::SeqCst),
        0,
        "pre-spawn realtime rebind must prevent queued voice start from opening a realtime session"
    );
    let voice_status: Value = parse_json(&call_route(&h.kernel, "GET", "/voice", None).await);
    assert_eq!(voice_status["active"], json!(false));

    assert_eq!(
        h.audio.mic_open_count(),
        0,
        "cancelled pre-spawn voice starts must never start native microphone capture"
    );
    let calls = h.bridge.recorded_calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.method == "surface.publish_hud_note" && c.params["kind"] == json!("trouble")),
        "intentional pre-spawn voice startup cancellations must not flash trouble HUD toasts: {calls:?}"
    );
}

#[tokio::test]
async fn in_flight_voice_start_cancellation_emits_no_trouble_toast_while_real_failure_does() {
    let h = setup_with_event_bridge(&["llm:realtime"]).await;
    let open_calls = Arc::new(AtomicUsize::new(0));
    let first_entered = Arc::new(Notify::new());
    let broker = Arc::new(BlockingThenFailingBroker {
        open_calls: Arc::clone(&open_calls),
        first_entered: Arc::clone(&first_entered),
    });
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
        .expect("mount blocking realtime binder");

    // 1. Start voice -> blocks inside broker.open_session, then cancel via voice_control(stop).
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "start",
            "timestamp_ms": 1_700_000_200
        }),
    );
    tokio::time::timeout(Duration::from_secs(2), first_entered.notified())
        .await
        .expect("first voice start must enter broker.open_session");

    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "stop",
            "timestamp_ms": 1_700_000_201
        }),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    let trouble_notes_after_cancel: Vec<_> = h
        .bridge
        .recorded_calls()
        .into_iter()
        .filter(|c| c.method == "surface.publish_hud_note" && c.params["kind"] == json!("trouble"))
        .collect();
    assert!(
        trouble_notes_after_cancel.is_empty(),
        "intentional in-flight voice startup stop must NOT emit a trouble HUD toast, got: {trouble_notes_after_cancel:?}"
    );
    assert_eq!(
        h.audio.mic_open_count(),
        0,
        "cancelled in-flight startup must never open native mic capture"
    );

    // 2. Subsequent genuine realtime failure MUST emit a trouble HUD toast with voice_start_failed.
    h.bridge.emit_notification(
        "surface.voice_control",
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "action": "start",
            "timestamp_ms": 1_700_000_202
        }),
    );
    let notes = wait_for_bridge_calls(&h.bridge, "surface.publish_hud_note", 1).await;
    assert!(
        notes.iter().any(|n| {
            n["kind"] == json!("trouble")
                && n["code"] == json!("voice_start_failed")
                && n["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("simulated realtime outage"))
        }),
        "genuine realtime open_session error must emit trouble HUD note, got: {notes:?}"
    );
}

#[tokio::test]
async fn pre_spawn_emergency_stop_aborts_queued_prompt_submitted_before_execution() {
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

    let local = PrincipalContext::local_desktop();

    // 1. Queue local directive prompt_submitted, then immediately fire pill_stop epoch bump before it runs.
    let local_prompt = EventEnvelope::new(
        TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED,
        "host",
        &local,
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "text": "/scroll 600",
            "reset_session": false,
            "timestamp_ms": 1_700_000_300
        }),
    );
    let pill_stop = EventEnvelope::new(
        TOPIC_DESKTOP_EPOCH_BUMPED,
        "host",
        &local,
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "reason": "pill_stop",
            "epoch": 2
        }),
    );
    h.kernel.events().publish(local_prompt).await;
    h.kernel.events().publish(pill_stop).await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert!(
        !h.driver
            .recorded_actions()
            .iter()
            .any(|a| matches!(a, FakeDesktopAction::MouseScroll { .. })),
        "pre-spawn emergency stop must abort queued local prompt before execution; actions={:?}",
        h.driver.recorded_actions()
    );
    assert!(
        !h.bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method == "consent.request"),
        "aborted queued local prompt must never reach Guard consent.request"
    );

    // 2. Queue natural-language prompt_submitted, then immediately invoke POST /stop before it runs.
    let agent_prompt = EventEnvelope::new(
        TOPIC_DESKTOP_SURFACE_PROMPT_SUBMITTED,
        "host",
        &local,
        json!({
            "plugin_id": OPENSKY_PLUGIN_ID,
            "generation": h.generation,
            "text": "Summarize quarterly metrics",
            "reset_session": true,
            "timestamp_ms": 1_700_000_301
        }),
    );
    h.kernel.events().publish(agent_prompt).await;
    let stop_resp = call_route(&h.kernel, "POST", "/stop", None).await;
    assert_eq!(stop_resp.status, 200);
    tokio::time::sleep(Duration::from_millis(60)).await;

    assert!(
        recorded_sends.lock().unwrap().is_empty(),
        "pre-spawn emergency stop must abort queued agent prompt before agent.command.send_message"
    );
    assert!(
        !h.bridge
            .recorded_calls()
            .iter()
            .any(|c| c.method == "surface.publish_hud_note"),
        "aborted queued prompts must not publish stale action/reply/trouble HUD notes"
    );
}

#[tokio::test]
async fn unmuting_during_active_host_consent_mute_keeps_hud_state_and_dto_muted_then_resumes() {
    let h = setup_with_event_bridge(&["llm:realtime"]).await;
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

    let start_resp = call_route(
        &h.kernel,
        "POST",
        "/voice",
        Some(json!({ "action": "start" })),
    )
    .await;
    assert_eq!(start_resp.status, 200);

    assert_eq!(h.audio.mic_open_count(), 1);

    // Soft-mute first, then engage Host hard approval consent mute lock.
    let mute_resp = call_route(
        &h.kernel,
        "POST",
        "/voice",
        Some(json!({ "action": "mute" })),
    )
    .await;
    assert_eq!(mute_resp.status, 200);
    let mute_dto: Value = parse_json(&mute_resp);
    assert_eq!(mute_dto["muted"], json!(true));

    let consent_mute_guard = h.consent.acquire_audio_mute();
    let calls_before_unmute = h.bridge.recorded_calls().len();

    // Unmuting while Host consent mute is held must report muted=true in DTO, HUD level, AND HUD state!
    let unmute_resp = call_route(
        &h.kernel,
        "POST",
        "/voice",
        Some(json!({ "action": "unmute" })),
    )
    .await;
    assert_eq!(unmute_resp.status, 200);
    let unmute_dto: Value = parse_json(&unmute_resp);
    assert_eq!(
        unmute_dto["muted"],
        json!(true),
        "unmute response DTO must reflect active Host consent mute lock"
    );
    assert_eq!(unmute_dto["rms"], json!(0.0));

    let calls_after_unmute = &h.bridge.recorded_calls()[calls_before_unmute..];
    let level_call = calls_after_unmute
        .iter()
        .find(|c| c.method == "surface.publish_hud_audio_level")
        .expect("PublishHudAudioLevel emitted on unmute");
    assert_eq!(level_call.params["muted"], json!(true));
    assert_eq!(level_call.params["rms"], json!(0.0));

    let state_call = calls_after_unmute
        .iter()
        .find(|c| c.method == "surface.publish_hud_state")
        .expect("PublishHudState emitted on unmute");
    assert_eq!(state_call.params["voice_active"], json!(true));
    assert_eq!(
        state_call.params["voice_muted"],
        json!(true),
        "PublishHudState must NOT contradict active consent mute lock"
    );
    assert_eq!(state_call.params["status_label"], json!("Muted"));

    // Inbound native mic frame while consent mute guard is held is still dropped by Host.
    let pcm = make_pcm16_tone(12_000, 320);
    assert!(h.audio.emit_mic_frame(pcm.clone()));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !outbound
            .lock()
            .unwrap()
            .iter()
            .any(|f| matches!(f, RealtimeClientFrame::AudioPcm16 { .. })),
        "Host consent mute lock must drop mic frames even after soft-unmute"
    );

    // Once Host consent mute closes, soft-mute is already false so mic audio resumes cleanly!
    drop(consent_mute_guard);
    tokio::time::sleep(Duration::from_millis(90)).await;
    let level_count_before_resume = h
        .bridge
        .recorded_calls()
        .iter()
        .filter(|c| c.method == "surface.publish_hud_audio_level")
        .count();
    assert!(h.audio.emit_mic_frame(pcm));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if outbound
            .lock()
            .unwrap()
            .iter()
            .any(|f| matches!(f, RealtimeClientFrame::AudioPcm16 { .. }))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "audio must resume forwarding automatically after consent mute guard drops"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let resumed_levels = wait_for_bridge_calls(
        &h.bridge,
        "surface.publish_hud_audio_level",
        level_count_before_resume + 1,
    )
    .await;
    let last_level = resumed_levels.last().expect("resumed audio level");
    assert_eq!(last_level["muted"], json!(false));
    assert!(last_level["rms"].as_f64().unwrap_or(0.0) > 0.0);

    let _ = call_route(&h.kernel, "POST", "/stop", None).await;
}
