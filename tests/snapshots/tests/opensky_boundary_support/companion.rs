//! Companion Drain-Then-Swap and Standby boundary scenario support for
//! `opensky_desktop_boundary.rs`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use agistack_agent_runtime_contracts::tool_invoke_topic;
use agistack_desktop_control::{
    CompanionProcessHandle, CompanionSpawnRequest, CompanionSpawner, CompanionToggleCallback,
    ConsentTokenRegistry, DesktopControlPort, DesktopHardwareArbiter, DesktopNativeDriver,
    FakeDesktopAction, FakeDesktopDriver, FakeSurfaceBridge, HudExclusionRegistry,
    NativeSurfaceSupervisor, NativeSurfaceTransport, SupervisorConfig, SurfaceBridgeTransport,
};
use agistack_desktop_surface_protocol::{
    read_frame_optional, write_frame, CaptureExclusionMode, ConsentInputProvenance,
    HostToUiMessage, HudMode, NativeWindowHandle, ShutdownReason, SurfaceIpcStream,
    UiSurfaceCapabilities, UiToHostMessage, WindowRole, PROTOCOL_VERSION,
};
use agistack_opensky_contracts::{OPENSKY_PLUGIN_ID, TOOL_DESKTOP};
use agistack_opensky_plugin::{OpenskyFactory, OpenskyPlugin};
use agistack_plugins::PluginManager;
use agistack_ptc_wasm::WasmtimePtcRuntime;
use agistack_runtime::{
    EventEnvelope, HostKernel, InMemoryScopedStorage, PrincipalContext, ScopedDesktopPort,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::{make_pay_control, wire_tokio_spawners};

struct BoundaryMockCompanion {
    request: CompanionSpawnRequest,
    outbound_tx: mpsc::UnboundedSender<UiToHostMessage>,
    inbound_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<HostToUiMessage>>,
}

impl BoundaryMockCompanion {
    fn send(&self, msg: UiToHostMessage) {
        let _ = self.outbound_tx.send(msg);
    }

    async fn recv_until<F>(&self, timeout: Duration, mut pred: F) -> HostToUiMessage
    where
        F: FnMut(&HostToUiMessage) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.inbound_rx.lock().await;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for HostToUiMessage"
            );
            let msg = tokio::time::timeout(remaining, rx.recv())
                .await
                .expect("timed out waiting for HostToUiMessage")
                .expect("companion inbound channel closed");
            if pred(&msg) {
                return msg;
            }
        }
    }
}

struct BoundaryMockProc {
    pid: u32,
    exit_rx: watch::Receiver<Option<Option<i32>>>,
    kill_tx: Mutex<Option<tokio::sync::oneshot::Sender<Option<i32>>>>,
}

#[async_trait]
impl CompanionProcessHandle for BoundaryMockProc {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    async fn wait_exit(&self) -> Result<Option<i32>, String> {
        let mut rx = self.exit_rx.clone();
        loop {
            if let Some(code) = *rx.borrow_and_update() {
                return Ok(code);
            }
            rx.changed().await.map_err(|_| "closed".to_string())?;
        }
    }

    async fn terminate(&self) -> Result<(), String> {
        if let Some(tx) = self.kill_tx.lock().unwrap().take() {
            let _ = tx.send(Some(-9));
        }
        let _ = self.wait_exit().await;
        Ok(())
    }
}

struct BoundaryMockSpawner {
    next_pid: AtomicU32,
    spawn_count: AtomicUsize,
    tx: mpsc::UnboundedSender<Arc<BoundaryMockCompanion>>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Arc<BoundaryMockCompanion>>>,
}

impl BoundaryMockSpawner {
    fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            next_pid: AtomicU32::new(50_000),
            spawn_count: AtomicUsize::new(0),
            tx,
            rx: tokio::sync::Mutex::new(rx),
        })
    }

    fn spawn_count(&self) -> usize {
        self.spawn_count.load(Ordering::SeqCst)
    }

    async fn next_client(&self) -> Arc<BoundaryMockCompanion> {
        let mut rx = self.rx.lock().await;
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("expected spawned mock companion")
            .unwrap()
    }
}

#[async_trait]
impl CompanionSpawner for BoundaryMockSpawner {
    async fn spawn(
        &self,
        request: CompanionSpawnRequest,
    ) -> Result<Arc<dyn CompanionProcessHandle>, String> {
        self.spawn_count.fetch_add(1, Ordering::SeqCst);
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<UiToHostMessage>();
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<HostToUiMessage>();
        let (exit_tx, exit_rx) = watch::channel(None);
        let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<Option<i32>>();

        let _ = self.tx.send(Arc::new(BoundaryMockCompanion {
            request: request.clone(),
            outbound_tx,
            inbound_rx: tokio::sync::Mutex::new(inbound_rx),
        }));

        tokio::spawn(async move {
            let Ok(mut stream) = SurfaceIpcStream::connect(&request.bootstrap.endpoint).await
            else {
                let _ = exit_tx.send(Some(Some(1)));
                return;
            };
            let hello = UiToHostMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                nonce: request.bootstrap.nonce.clone(),
                pid,
                platform: "linux-boundary".into(),
                capabilities: UiSurfaceCapabilities {
                    pill: true,
                    overlay: true,
                    approval: true,
                    tray: true,
                    global_hotkeys: true,
                    inline_ime: true,
                    capture_exclusion: CaptureExclusionMode::NativeVerified,
                },
            };
            if write_frame(&mut stream, &hello).await.is_err() {
                let _ = exit_tx.send(Some(Some(1)));
                return;
            }
            let Ok(Some(welcome)) = read_frame_optional::<_, HostToUiMessage>(&mut stream).await
            else {
                let _ = exit_tx.send(Some(Some(2)));
                return;
            };
            let _ = inbound_tx.send(welcome);
            let (mut reader, mut writer) = tokio::io::split(stream);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut kill_rx => break,
                    out = outbound_rx.recv() => {
                        let Some(msg) = out else { break; };
                        if write_frame(&mut writer, &msg).await.is_err() { break; }
                    }
                    inc = read_frame_optional::<_, HostToUiMessage>(&mut reader) => {
                        match inc {
                            Ok(Some(msg)) => {
                                let stop = matches!(msg, HostToUiMessage::Shutdown { .. });
                                let _ = inbound_tx.send(msg);
                                if stop { break; }
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
            let _ = exit_tx.send(Some(Some(0)));
        });

        Ok(Arc::new(BoundaryMockProc {
            pid,
            exit_rx,
            kill_tx: Mutex::new(Some(kill_tx)),
        }))
    }
}

struct PmToggleAdapter {
    pm: Weak<PluginManager>,
}

#[async_trait]
impl CompanionToggleCallback for PmToggleAdapter {
    async fn toggle_bound_plugin(
        &self,
        plugin_id: &str,
        enabled: bool,
        expected_patch_revision: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let pm = self.pm.upgrade().ok_or("plugin manager dropped")?;
        pm.toggle_plugin_at_revision(plugin_id, enabled, false, expected_patch_revision)
            .await?;
        Ok(pm.patch_revision().ok())
    }

    async fn current_patch_revision(&self) -> Option<u64> {
        self.pm.upgrade()?.patch_revision().ok()
    }
}

/// Exercises Companion Drain-Then-Swap on parallel V1 -> V2 upgrade with an open
/// Approval Card and Standby / scoped `TogglePlugin` CAS through `PluginManager`.
pub async fn run_companion_drain_then_swap_and_standby_scenario() {
    let tmp = tempfile::tempdir().unwrap();
    let kernel = HostKernel::new("desktop");
    wire_tokio_spawners(&kernel);
    kernel.attach_storage_port(Arc::new(InMemoryScopedStorage::new()));

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let hud_exclusion = Arc::new(HudExclusionRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    driver.set_controls(vec![make_pay_control()]);
    let aux_bridge = Arc::new(FakeSurfaceBridge::new());
    let spawner = BoundaryMockSpawner::new();

    let supervisor = NativeSurfaceSupervisor::new_with_spawner(
        tmp.path().to_path_buf(),
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&hud_exclusion),
        Arc::clone(&aux_bridge) as Arc<dyn SurfaceBridgeTransport>,
        Arc::clone(&spawner) as Arc<dyn CompanionSpawner>,
        SupervisorConfig {
            min_consent_settle: Duration::from_millis(20),
            ..SupervisorConfig::default()
        },
    );
    supervisor.attach_driver(Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>);

    let transport = Arc::new(NativeSurfaceTransport::new(
        Arc::clone(&supervisor),
        Arc::clone(&aux_bridge) as Arc<dyn SurfaceBridgeTransport>,
    ));
    let port = Arc::new(
        DesktopControlPort::new(
            Arc::clone(&arbiter),
            Arc::clone(&consent),
            Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&transport) as Arc<dyn SurfaceBridgeTransport>,
        )
        .with_hud_exclusion(Arc::clone(&hud_exclusion))
        .with_companion_supervisor(Arc::clone(&supervisor))
        .with_data_dir(tmp.path().to_path_buf()),
    );
    port.attach_host_event_bridge(kernel.clone());
    kernel.attach_desktop_port(Arc::clone(&port) as Arc<dyn ScopedDesktopPort>);

    // 1. Mount Opensky V1 via PluginManager and activate companion V1 under G1.
    let pm = PluginManager::new(
        "desktop",
        tmp.path(),
        kernel.clone(),
        Arc::new(WasmtimePtcRuntime::new()),
    );
    pm.register_native_plugin(Arc::new(OpenskyFactory::new()));
    pm.bootstrap_all(&[OPENSKY_PLUGIN_ID.into()]).await;
    supervisor.attach_toggle_callback(Arc::new(PmToggleAdapter {
        pm: Arc::downgrade(&pm),
    }));
    let initial_rev = pm.patch_revision().unwrap();
    supervisor.set_patch_revision(Some(initial_rev));

    let g1 = kernel
        .context()
        .plugin_registry()
        .active_generation(OPENSKY_PLUGIN_ID)
        .expect("V1 active generation");
    supervisor
        .on_plugin_activated(
            OPENSKY_PLUGIN_ID,
            g1,
            PathBuf::from("/fake/opensky-ui-v1"),
            "sha-v1".into(),
            "en".into(),
        )
        .await
        .unwrap();
    let v1_ui = spawner.next_client().await;
    let _welcome = v1_ui
        .recv_until(Duration::from_secs(2), |m| {
            matches!(m, HostToUiMessage::Welcome { .. })
        })
        .await;

    // 2. Open a real risky desktop click under V1 (G1) -> Approval Card opens on V1 companion.
    let principal = PrincipalContext::local_desktop();
    let v1_binding = kernel
        .events()
        .bind_execution(kernel.scope(), &principal)
        .unwrap();
    let v1_kernel = kernel.clone();
    let v1_principal = principal.clone();
    let v1_task = tokio::spawn(async move {
        let env = EventEnvelope::new(
            tool_invoke_topic(TOOL_DESKTOP),
            "agistack.agent-runtime",
            &v1_principal,
            json!({
                "session_id": "companion-drain-session",
                "arguments": {
                    "actions": [{
                        "action": "click",
                        "effect": "Click Pay $100 button",
                        "x": 115.0,
                        "y": 95.0,
                    }]
                }
            }),
        );
        v1_binding.run(v1_kernel.events().request(env)).await
    });

    let request_id = match v1_ui
        .recv_until(Duration::from_secs(3), |m| {
            matches!(m, HostToUiMessage::ConsentPromptOpen { .. })
        })
        .await
    {
        HostToUiMessage::ConsentPromptOpen {
            request_id,
            generation,
            ..
        } => {
            assert_eq!(generation, g1);
            request_id
        }
        _ => unreachable!(),
    };
    assert!(consent.audio_muted());

    // 3. Stage and commit V2 while V1 Approval Card is open -> Case B defers companion swap!
    let epoch_before = arbiter.current_epoch();
    let batch = kernel
        .defer_lifecycle([OPENSKY_PLUGIN_ID].into_iter())
        .unwrap();
    batch.preserve_executions(OPENSKY_PLUGIN_ID).unwrap();
    batch
        .view()
        .run(async {
            kernel
                .unload_plugin(OPENSKY_PLUGIN_ID, false)
                .await
                .unwrap();
            kernel
                .mount_plugin(Arc::new(OpenskyPlugin::new()), None, None)
                .await
                .unwrap();
        })
        .await;
    batch.commit().await;

    let g2 = kernel
        .context()
        .plugin_registry()
        .active_generation(OPENSKY_PLUGIN_ID)
        .expect("V2 active generation");
    assert!(g2 > g1);

    supervisor
        .on_plugin_activated(
            OPENSKY_PLUGIN_ID,
            g2,
            PathBuf::from("/fake/opensky-ui-v2"),
            "sha-v2".into(),
            "en".into(),
        )
        .await
        .unwrap();
    assert_eq!(
        spawner.spawn_count(),
        1,
        "V1 companion must stay alive until G1 Approval Card drains"
    );
    assert_eq!(arbiter.current_epoch(), epoch_before);

    // 4. Approve G1 on V1 companion -> G1 finishes click & releases G1 -> V2 companion swaps cleanly!
    tokio::time::sleep(Duration::from_millis(30)).await;
    v1_ui.send(UiToHostMessage::ConsentVerdict {
        request_id,
        approved: true,
        reason: None,
        elapsed_ms: 450,
        scroll_reached_bottom: true,
        input_provenance: ConsentInputProvenance::PhysicalClick,
    });
    let v1_res = tokio::time::timeout(Duration::from_secs(3), v1_task)
        .await
        .expect("V1 click task must complete")
        .unwrap()
        .unwrap();
    let v1_out: Value = serde_json::from_str(v1_res["output"].as_str().unwrap()).unwrap();
    assert_eq!(v1_out["ok"], true);
    assert!(driver
        .recorded_actions()
        .iter()
        .any(|a| matches!(a, FakeDesktopAction::MouseClick { .. })));

    let v1_shutdown = v1_ui
        .recv_until(Duration::from_secs(3), |m| {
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

    let v2_ui = spawner.next_client().await;
    assert_eq!(v2_ui.request.program_sha256, "sha-v2");
    assert_eq!(v2_ui.request.generation, g2);
    let _welcome_v2 = v2_ui
        .recv_until(Duration::from_secs(2), |m| {
            matches!(m, HostToUiMessage::Welcome { .. })
        })
        .await;
    assert_eq!(
        arbiter.current_epoch(),
        epoch_before,
        "V1 -> V2 companion drain-then-swap must NOT bump DesktopEpoch"
    );

    // 5. Companion registers HUD handles, then toggles plugin disabled via scoped TogglePlugin CAS.
    v2_ui.send(UiToHostMessage::WindowHandlesUpdated {
        handles: vec![NativeWindowHandle {
            role: WindowRole::Pill,
            native_id: 9001,
            display_id: None,
        }],
        capture_exclusion: CaptureExclusionMode::NativeVerified,
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while port.hud_exclusion().window_ids() != vec![9001] {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Stale patch_revision fails closed; matching revision disables into Standby.
    v2_ui.send(UiToHostMessage::TogglePlugin {
        enabled: false,
        expected_patch_revision: Some(initial_rev + 42),
    });
    let _rejected = v2_ui
        .recv_until(Duration::from_secs(2), |m| {
            matches!(
                m,
                HostToUiMessage::LifecycleSnapshot(s) if s.enabled && s.standby_notice.is_some()
            )
        })
        .await;
    assert!(kernel
        .context()
        .plugin_registry()
        .is_active(OPENSKY_PLUGIN_ID));

    v2_ui.send(UiToHostMessage::TogglePlugin {
        enabled: false,
        expected_patch_revision: Some(initial_rev),
    });
    let standby = v2_ui
        .recv_until(Duration::from_secs(2), |m| {
            matches!(
                m,
                HostToUiMessage::LifecycleSnapshot(s) if !s.enabled && s.mode == HudMode::Standby
            )
        })
        .await;
    let next_rev = match standby {
        HostToUiMessage::LifecycleSnapshot(s) => s.patch_revision.expect("updated revision"),
        _ => unreachable!(),
    };
    assert!(!kernel
        .context()
        .plugin_registry()
        .is_active(OPENSKY_PLUGIN_ID));
    assert!(port.hud_exclusion().window_ids().is_empty());
    assert!(supervisor.is_connected());

    // Re-enable from Standby via scoped TogglePlugin with updated patch_revision.
    v2_ui.send(UiToHostMessage::TogglePlugin {
        enabled: true,
        expected_patch_revision: Some(next_rev),
    });
    let _reenabled = v2_ui
        .recv_until(
            Duration::from_secs(2),
            |m| matches!(m, HostToUiMessage::LifecycleSnapshot(s) if s.enabled),
        )
        .await;
    assert!(kernel
        .context()
        .plugin_registry()
        .is_active(OPENSKY_PLUGIN_ID));
    assert_eq!(spawner.spawn_count(), 2);

    supervisor.shutdown().await;
    kernel.dispose().await;
}
