//! Reusable mock companion spawner, IPC client harness, and mock toggle
//! callback for [`crate::companion_supervisor_tests`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_desktop_surface_protocol::{
    read_frame_optional, write_frame, CaptureExclusionMode, HostToUiMessage, SurfaceIpcStream,
    UiSurfaceCapabilities, UiToHostMessage, PROTOCOL_VERSION,
};
use async_trait::async_trait;
use tokio::sync::{mpsc, watch};

use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{FakeSurfaceBridge, SurfaceBridgeTransport};
use crate::companion_supervisor::{
    CompanionProcessHandle, CompanionSpawnRequest, CompanionSpawner, CompanionToggleCallback,
    NativeSurfaceSupervisor, SupervisorConfig,
};
use crate::companion_transport::NativeSurfaceTransport;
use crate::consent::ConsentTokenRegistry;
use crate::driver::DesktopNativeDriver;
use crate::driver_fake::FakeDesktopDriver;
use crate::hud_exclusion::HudExclusionRegistry;
use crate::port::DesktopControlPort;

pub(crate) struct MockCompanionClient {
    pub(crate) request: CompanionSpawnRequest,
    outbound_tx: mpsc::UnboundedSender<UiToHostMessage>,
    inbound_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<HostToUiMessage>>,
    crash_tx: StdMutex<Option<tokio::sync::oneshot::Sender<Option<i32>>>>,
}

impl MockCompanionClient {
    pub(crate) fn send(&self, msg: UiToHostMessage) {
        let _ = self.outbound_tx.send(msg);
    }

    pub(crate) async fn recv(&self, timeout: Duration) -> HostToUiMessage {
        let mut rx = self.inbound_rx.lock().await;
        tokio::time::timeout(timeout, rx.recv())
            .await
            .expect("timed out waiting for HostToUiMessage")
            .expect("companion inbound stream closed unexpectedly")
    }

    pub(crate) async fn recv_until<F>(&self, timeout: Duration, mut predicate: F) -> HostToUiMessage
    where
        F: FnMut(&HostToUiMessage) -> bool,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut rx = self.inbound_rx.lock().await;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for matching HostToUiMessage"
            );
            let msg = tokio::time::timeout(remaining, rx.recv())
                .await
                .expect("timed out waiting for matching HostToUiMessage")
                .expect("companion inbound stream closed before matching message");
            if predicate(&msg) {
                return msg;
            }
        }
    }

    pub(crate) fn simulate_crash(&self, exit_code: i32) {
        if let Some(tx) = self.crash_tx.lock().unwrap().take() {
            let _ = tx.send(Some(exit_code));
        }
    }
}

struct MockProcessHandle {
    pid: u32,
    exit_rx: watch::Receiver<Option<Option<i32>>>,
    kill_tx: StdMutex<Option<tokio::sync::oneshot::Sender<Option<i32>>>>,
}

#[async_trait]
impl CompanionProcessHandle for MockProcessHandle {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    async fn wait_exit(&self) -> Result<Option<i32>, String> {
        let mut rx = self.exit_rx.clone();
        loop {
            if let Some(code) = *rx.borrow_and_update() {
                return Ok(code);
            }
            rx.changed()
                .await
                .map_err(|_| "mock process channel closed".to_string())?;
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

#[derive(Clone, Copy)]
pub(crate) enum SpawnBehavior {
    Normal,
    BadNonceOnly,
    RogueThenNormal,
    CrashImmediatelyAfterHello,
    HangBeforeHello,
}

pub(crate) struct MockCompanionSpawner {
    next_pid: AtomicU32,
    spawn_count: AtomicUsize,
    behaviors: StdMutex<VecDeque<SpawnBehavior>>,
    spawned_tx: mpsc::UnboundedSender<Arc<MockCompanionClient>>,
    spawned_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Arc<MockCompanionClient>>>,
    pub(crate) rogue_rejected: Arc<AtomicBool>,
}

impl MockCompanionSpawner {
    pub(crate) fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            next_pid: AtomicU32::new(40_000),
            spawn_count: AtomicUsize::new(0),
            behaviors: StdMutex::new(VecDeque::new()),
            spawned_tx: tx,
            spawned_rx: tokio::sync::Mutex::new(rx),
            rogue_rejected: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn enqueue_behavior(&self, behavior: SpawnBehavior) {
        self.behaviors.lock().unwrap().push_back(behavior);
    }

    pub(crate) fn spawn_count(&self) -> usize {
        self.spawn_count.load(Ordering::SeqCst)
    }

    pub(crate) async fn next_client(&self, timeout: Duration) -> Arc<MockCompanionClient> {
        let mut rx = self.spawned_rx.lock().await;
        tokio::time::timeout(timeout, rx.recv())
            .await
            .expect("timed out waiting for spawned mock companion")
            .expect("spawned companion channel closed")
    }
}

#[async_trait]
impl CompanionSpawner for MockCompanionSpawner {
    async fn spawn(
        &self,
        request: CompanionSpawnRequest,
    ) -> Result<Arc<dyn CompanionProcessHandle>, String> {
        self.spawn_count.fetch_add(1, Ordering::SeqCst);
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        let behavior = self
            .behaviors
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(SpawnBehavior::Normal);

        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<UiToHostMessage>();
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<HostToUiMessage>();
        let (exit_tx, exit_rx) = watch::channel(None);
        let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<Option<i32>>();
        let (crash_tx, mut crash_rx) = tokio::sync::oneshot::channel::<Option<i32>>();

        let client = Arc::new(MockCompanionClient {
            request: request.clone(),
            outbound_tx,
            inbound_rx: tokio::sync::Mutex::new(inbound_rx),
            crash_tx: StdMutex::new(Some(crash_tx)),
        });
        let _ = self.spawned_tx.send(Arc::clone(&client));

        let rogue_rejected = Arc::clone(&self.rogue_rejected);
        tokio::spawn(async move {
            if matches!(behavior, SpawnBehavior::HangBeforeHello) {
                let code = tokio::select! {
                    biased;
                    c = &mut kill_rx => c.unwrap_or(Some(-9)),
                    c = &mut crash_rx => c.unwrap_or(Some(139)),
                };
                let _ = exit_tx.send(Some(code));
                return;
            }
            let handshake = async {
                if matches!(behavior, SpawnBehavior::RogueThenNormal) {
                    if let Ok(mut rogue) =
                        SurfaceIpcStream::connect(&request.bootstrap.endpoint).await
                    {
                        let bad_hello = UiToHostMessage::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            nonce: "0".repeat(64),
                            pid: pid + 900,
                            platform: "test".into(),
                            capabilities: UiSurfaceCapabilities::default(),
                        };
                        let _ = write_frame(&mut rogue, &bad_hello).await;
                        let reply = read_frame_optional::<_, HostToUiMessage>(&mut rogue).await;
                        if matches!(reply, Ok(None) | Err(_)) {
                            rogue_rejected.store(true, Ordering::SeqCst);
                        }
                    }
                }

                let mut stream = SurfaceIpcStream::connect(&request.bootstrap.endpoint)
                    .await
                    .map_err(|_| Some(1))?;

                let nonce = match behavior {
                    SpawnBehavior::BadNonceOnly => "f".repeat(64),
                    _ => request.bootstrap.nonce.clone(),
                };
                let hello = UiToHostMessage::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    nonce,
                    pid,
                    platform: "linux-test".into(),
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
                write_frame(&mut stream, &hello)
                    .await
                    .map_err(|_| Some(1))?;

                match read_frame_optional::<_, HostToUiMessage>(&mut stream).await {
                    Ok(Some(welcome)) => {
                        let _ = inbound_tx.send(welcome);
                        Ok(stream)
                    }
                    Ok(None) | Err(_) => Err(Some(2)),
                }
            };

            let stream = tokio::select! {
                biased;
                code = &mut kill_rx => {
                    let _ = exit_tx.send(Some(code.unwrap_or(Some(-9))));
                    return;
                }
                res = handshake => match res {
                    Ok(s) => s,
                    Err(code) => {
                        let _ = exit_tx.send(Some(code));
                        return;
                    }
                }
            };

            if matches!(behavior, SpawnBehavior::CrashImmediatelyAfterHello) {
                drop(stream);
                let _ = exit_tx.send(Some(Some(139)));
                return;
            }

            let (mut reader, mut writer) = tokio::io::split(stream);
            let mut exit_code: Option<i32> = Some(0);
            loop {
                tokio::select! {
                    biased;
                    code = &mut crash_rx => { exit_code = code.unwrap_or(Some(139)); break; }
                    code = &mut kill_rx => { exit_code = code.unwrap_or(Some(-9)); break; }
                    maybe_out = outbound_rx.recv() => {
                        let Some(msg) = maybe_out else { break; };
                        if write_frame(&mut writer, &msg).await.is_err() { break; }
                    }
                    incoming = read_frame_optional::<_, HostToUiMessage>(&mut reader) => {
                        match incoming {
                            Ok(Some(msg)) => {
                                let is_shutdown = matches!(msg, HostToUiMessage::Shutdown { .. });
                                let _ = inbound_tx.send(msg);
                                if is_shutdown { exit_code = Some(0); break; }
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
            let _ = exit_tx.send(Some(exit_code));
        });

        Ok(Arc::new(MockProcessHandle {
            pid,
            exit_rx,
            kill_tx: StdMutex::new(Some(kill_tx)),
        }))
    }
}

pub(crate) struct TestHarness {
    _tmp: tempfile::TempDir,
    pub(crate) arbiter: Arc<DesktopHardwareArbiter>,
    pub(crate) consent: Arc<ConsentTokenRegistry>,
    pub(crate) hud_exclusion: Arc<HudExclusionRegistry>,
    pub(crate) driver: Arc<FakeDesktopDriver>,
    pub(crate) aux_bridge: Arc<FakeSurfaceBridge>,
    pub(crate) audio: Arc<crate::native_audio_in::FakeNativeAudioBackend>,
    pub(crate) recorder: Arc<crate::native_recording::FakeNativeRecorderBackend>,
    pub(crate) spawner: Arc<MockCompanionSpawner>,
    pub(crate) supervisor: Arc<NativeSurfaceSupervisor>,
    pub(crate) transport: Arc<NativeSurfaceTransport>,
    pub(crate) port: Arc<DesktopControlPort>,
}

pub(crate) fn build_harness(config: SupervisorConfig) -> TestHarness {
    let tmp = tempfile::tempdir().unwrap();
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let hud_exclusion = Arc::new(HudExclusionRegistry::new());
    let driver = Arc::new(FakeDesktopDriver::new());
    let aux_bridge = Arc::new(FakeSurfaceBridge::new());
    let audio = Arc::new(crate::native_audio_in::FakeNativeAudioBackend::new());
    let recorder = Arc::new(crate::native_recording::FakeNativeRecorderBackend::new());
    let spawner = MockCompanionSpawner::new();

    let supervisor = NativeSurfaceSupervisor::new_with_spawner(
        tmp.path().to_path_buf(),
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&hud_exclusion),
        Arc::clone(&aux_bridge) as Arc<dyn SurfaceBridgeTransport>,
        Arc::clone(&spawner) as Arc<dyn CompanionSpawner>,
        config,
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
        .with_audio_backend(
            Arc::clone(&audio) as Arc<dyn crate::native_audio_in::NativeAudioBackend>
        )
        .with_recorder_backend(
            Arc::clone(&recorder) as Arc<dyn crate::native_recording::NativeRecorderBackend>
        )
        .with_data_dir(tmp.path().to_path_buf()),
    );

    TestHarness {
        _tmp: tmp,
        arbiter,
        consent,
        hud_exclusion,
        driver,
        aux_bridge,
        audio,
        recorder,
        spawner,
        supervisor,
        transport,
        port,
    }
}

pub(crate) fn fast_test_config() -> SupervisorConfig {
    SupervisorConfig {
        handshake_timeout: Duration::from_secs(2),
        shutdown_grace: Duration::from_secs(1),
        max_restarts: 3,
        restart_window: Duration::from_secs(300),
        restart_backoff: vec![
            Duration::from_millis(10),
            Duration::from_millis(15),
            Duration::from_millis(20),
        ],
        min_consent_settle: Duration::from_millis(400),
    }
}

pub(crate) struct MockToggleState {
    pub(crate) revision: u64,
    pub(crate) enabled: bool,
    pub(crate) calls: Vec<(String, bool, Option<u64>)>,
}

pub(crate) struct MockToggleCallback {
    pub(crate) state: StdMutex<MockToggleState>,
    pub(crate) supervisor: Arc<NativeSurfaceSupervisor>,
}

#[async_trait]
impl CompanionToggleCallback for MockToggleCallback {
    async fn toggle_bound_plugin(
        &self,
        plugin_id: &str,
        enabled: bool,
        expected_patch_revision: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let next_rev = {
            let mut st = self.state.lock().unwrap();
            st.calls
                .push((plugin_id.to_owned(), enabled, expected_patch_revision));
            if let Some(expected) = expected_patch_revision {
                if expected != st.revision {
                    return Err(format!(
                        "plugin_manager/revision_conflict: expected {}, current {}",
                        expected, st.revision
                    ));
                }
            }
            st.enabled = enabled;
            st.revision += 1;
            st.revision
        };
        if !enabled {
            self.supervisor.set_patch_revision(Some(next_rev));
            self.supervisor.on_plugin_disabled(plugin_id).await;
        }
        Ok(Some(next_rev))
    }

    async fn current_patch_revision(&self) -> Option<u64> {
        Some(self.state.lock().unwrap().revision)
    }
}
