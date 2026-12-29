//! Real-process end-to-end integration tests spawning the compiled
//! `agistack-opensky-ui` binary behind `NativeSurfaceSupervisor`.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use agistack_desktop_control::{
    build_companion_command, CompanionProcessHandle, CompanionSpawnRequest, CompanionSpawner,
    CompanionToggleCallback, ConsentTokenRegistry, DesktopHardwareArbiter, FakeSurfaceBridge,
    HudExclusionRegistry, NativeSurfaceSupervisor, NativeSurfaceTransport, SupervisorConfig,
    SurfaceBridgeTransport,
};
use agistack_runtime::DesktopLeaseScope;
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::{oneshot, watch};
use zeroize::Zeroize;

fn find_built_binary(exe_name: &str) -> Option<PathBuf> {
    let current = std::env::current_exe().ok()?;
    for ancestor in current.ancestors().skip(1) {
        for candidate in [
            ancestor.join(exe_name),
            ancestor.join("debug").join(exe_name),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fallback = repo_root.join("target/debug").join(exe_name);
    fallback.is_file().then_some(fallback)
}

fn resolve_opensky_ui_binary() -> PathBuf {
    if let Ok(explicit) = std::env::var("AGISTACK_OPENSKY_UI_BIN") {
        let path = PathBuf::from(explicit);
        assert!(
            path.is_file(),
            "AGISTACK_OPENSKY_UI_BIN missing: {}",
            path.display()
        );
        return path;
    }
    let exe_name = if cfg!(windows) {
        "agistack-opensky-ui.exe"
    } else {
        "agistack-opensky-ui"
    };
    if let Some(found) = find_built_binary(exe_name) {
        return found;
    }

    static BUILT_BIN: OnceLock<PathBuf> = OnceLock::new();
    BUILT_BIN
        .get_or_init(|| {
            let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
            let status = Command::new("cargo")
                .args(["build", "-p", "agistack-opensky-ui", "--quiet"])
                .current_dir(&repo_root)
                .status()
                .expect("invoke cargo build -p agistack-opensky-ui");
            assert!(status.success(), "agistack-opensky-ui failed to build");
            find_built_binary(exe_name)
                .expect("agistack-opensky-ui binary not found after cargo build")
        })
        .clone()
}

struct SpawnedFakeUiProcess {
    pid: Option<u32>,
    exit_rx: watch::Receiver<Option<Result<Option<i32>, String>>>,
    kill_tx: StdMutex<Option<oneshot::Sender<()>>>,
}

#[async_trait]
impl CompanionProcessHandle for SpawnedFakeUiProcess {
    fn pid(&self) -> Option<u32> {
        self.pid
    }

    async fn wait_exit(&self) -> Result<Option<i32>, String> {
        let mut rx = self.exit_rx.clone();
        loop {
            if let Some(outcome) = rx.borrow_and_update().clone() {
                return outcome;
            }
            rx.changed()
                .await
                .map_err(|_| "process monitor closed".to_string())?;
        }
    }

    async fn terminate(&self) -> Result<(), String> {
        if let Some(tx) = self
            .kill_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.wait_exit()).await;
        Ok(())
    }
}

struct FakeUiBinarySpawner {
    commands_path: PathBuf,
    events_path: PathBuf,
    last_handle: StdMutex<Option<Arc<dyn CompanionProcessHandle>>>,
}

impl FakeUiBinarySpawner {
    fn new(commands_path: PathBuf, events_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            commands_path,
            events_path,
            last_handle: StdMutex::new(None),
        })
    }

    fn last_handle(&self) -> Option<Arc<dyn CompanionProcessHandle>> {
        self.last_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[async_trait]
impl CompanionSpawner for FakeUiBinarySpawner {
    async fn spawn(
        &self,
        request: CompanionSpawnRequest,
    ) -> Result<Arc<dyn CompanionProcessHandle>, String> {
        let mut cmd = build_companion_command(&request.program_path);
        cmd.args(["--backend", "fake", "--fake-commands"])
            .arg(&self.commands_path)
            .arg("--fake-events")
            .arg(&self.events_path);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", request.program_path.display()))?;
        let pid = child.id();

        if let Some(mut stdin) = child.stdin.take() {
            let mut line = serde_json::to_string(&request.bootstrap)
                .map_err(|e| format!("serialize bootstrap: {e}"))?;
            line.push('\n');
            let res = stdin.write_all(line.as_bytes()).await;
            line.zeroize();
            res.map_err(|e| format!("write bootstrap pipe: {e}"))?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("flush bootstrap pipe: {e}"))?;
            let _ = stdin.shutdown().await;
            drop(stdin);
        }

        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = &mut kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await.map(|s| s.code()).map_err(|e| e.to_string())
                }
                res = child.wait() => res.map(|s| s.code()).map_err(|e| e.to_string()),
            };
            let _ = exit_tx.send(Some(outcome));
        });

        let handle: Arc<dyn CompanionProcessHandle> = Arc::new(SpawnedFakeUiProcess {
            pid,
            exit_rx,
            kill_tx: StdMutex::new(Some(kill_tx)),
        });
        *self.last_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&handle));
        Ok(handle)
    }
}

struct RecordingToggleCallback {
    calls: StdMutex<Vec<(String, bool, Option<u64>)>>,
    revision: StdMutex<u64>,
}

impl RecordingToggleCallback {
    fn new(initial_revision: u64) -> Arc<Self> {
        Arc::new(Self {
            calls: StdMutex::new(Vec::new()),
            revision: StdMutex::new(initial_revision),
        })
    }

    fn calls(&self) -> Vec<(String, bool, Option<u64>)> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait]
impl CompanionToggleCallback for RecordingToggleCallback {
    async fn toggle_bound_plugin(
        &self,
        plugin_id: &str,
        enabled: bool,
        expected_patch_revision: Option<u64>,
    ) -> Result<Option<u64>, String> {
        let mut rev = self.revision.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(expected) = expected_patch_revision {
            if expected != *rev {
                return Err(format!("patch_revision_mismatch: {expected} != {}", *rev));
            }
        }
        *rev += 1;
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).push((
            plugin_id.to_owned(),
            enabled,
            expected_patch_revision,
        ));
        Ok(Some(*rev))
    }

    async fn current_patch_revision(&self) -> Option<u64> {
        Some(*self.revision.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn append_command(path: &Path, command: &Value) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open commands.jsonl");
    writeln!(file, "{command}").expect("write command");
    file.flush().expect("flush command");
}

async fn wait_for_event<F>(events_path: &Path, timeout: Duration, mut predicate: F) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(content) = std::fs::read_to_string(events_path) {
            for line in content.lines() {
                if let Ok(val) = serde_json::from_str::<Value>(line) {
                    if predicate(&val) {
                        return val;
                    }
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for fake UI event in {}",
            events_path.display()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn real_opensky_ui_process_full_lifecycle_ipc_e2e() {
    let binary = resolve_opensky_ui_binary();
    let dir = tempfile::tempdir().expect("tempdir");
    let commands_path = dir.path().join("commands.jsonl");
    let events_path = dir.path().join("events.jsonl");
    std::fs::write(&commands_path, "").expect("init commands");
    std::fs::write(&events_path, "").expect("init events");

    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let hud_exclusion = Arc::new(HudExclusionRegistry::new());
    let aux_bridge: Arc<dyn SurfaceBridgeTransport> = Arc::new(FakeSurfaceBridge::new());
    let spawner = FakeUiBinarySpawner::new(commands_path.clone(), events_path.clone());
    let toggle_cb = RecordingToggleCallback::new(1);

    let supervisor = NativeSurfaceSupervisor::new_with_spawner(
        dir.path().to_path_buf(),
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&hud_exclusion),
        Arc::clone(&aux_bridge),
        spawner.clone(),
        SupervisorConfig::default(),
    );
    let toggle_dyn: Arc<dyn CompanionToggleCallback> = toggle_cb.clone();
    supervisor.attach_toggle_callback(toggle_dyn);
    supervisor.set_patch_revision(Some(1));

    let transport = NativeSurfaceTransport::new(Arc::clone(&supervisor), Arc::clone(&aux_bridge));
    let mut notif_rx = supervisor.subscribe_notifications();
    let scope = DesktopLeaseScope {
        plugin_id: "agistack.opensky".into(),
        generation: 7,
        lease_id: "e2e-lease-1".into(),
    };

    // 1. Spawn real agistack-opensky-ui --backend fake & verify Hello / Welcome handshake.
    supervisor
        .on_plugin_activated(
            "agistack.opensky",
            7,
            binary,
            "sha256-e2e-test".into(),
            "zh-CN".into(),
        )
        .await
        .expect("spawn and handshake real agistack-opensky-ui");
    assert!(supervisor.is_connected());
    let welcome = wait_for_event(&events_path, Duration::from_secs(3), |v| {
        v["event"] == "welcome"
    })
    .await;
    assert_eq!(welcome["enabled"], json!(true));
    assert_eq!(welcome["locale"], json!("zh-CN"));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let state = transport
            .request("surface.query_state", Some(&scope), json!({}))
            .await
            .expect("query state");
        if state["excluded_window_ids"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // 2. VoiceTranscriptUpdate with long CJK partial transcript.
    let long_cjk = "请帮我把桌面上的季度财务分析报表导出成高清PDF并检查每一页的图表对齐情况，确保中文标题和数字格式全部完整无误，然后再把汇总说明发送到团队频道。".repeat(2);
    transport
        .request(
            "surface.publish_hud_transcript",
            Some(&scope),
            json!({ "seq": 1, "speaker": "user", "text": long_cjk, "is_final": false, "clear": false }),
        )
        .await
        .expect("publish voice transcript");
    let tx_ev = wait_for_event(&events_path, Duration::from_secs(2), |v| {
        v["event"] == "transcript"
    })
    .await;
    let pill_text = tx_ev["pill_text"].as_str().expect("pill_text");
    assert!(pill_text.ends_with("...") && pill_text.chars().count() <= 96);

    // 3. HudClearForRecordingRequest / Ack synchronous barrier.
    supervisor
        .request_hud_clear_for_recording(Duration::from_secs(2))
        .await
        .expect("recording clear ack");
    let clear_ev = wait_for_event(&events_path, Duration::from_secs(2), |v| {
        v["event"] == "hud_cleared_for_recording"
    })
    .await;
    assert!(clear_ev["pill_text"].is_null());

    // 4. EmergencyStop fast-path (< 10 ms) via clicking rendered Pill Stop button.
    let epoch_before = arbiter.current_epoch();
    let stop_started = Instant::now();
    append_command(
        &commands_path,
        &json!({ "action": "pill_click_button", "target": "stop" }),
    );
    let bump = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if let Ok(n) = notif_rx.recv().await {
                if n.method == "epoch.bump" {
                    return n;
                }
            }
        }
    })
    .await
    .expect("epoch.bump notification");
    let stop_elapsed = stop_started.elapsed();
    assert!(arbiter.current_epoch() > epoch_before);
    assert_eq!(bump.params["reason"], json!("pill_stop"));
    assert!(
        stop_elapsed < Duration::from_millis(10),
        "EmergencyStop E2E latency must be < 10 ms, measured {stop_elapsed:?}"
    );

    // 5. TogglePlugin(false) -> Standby -> TogglePlugin(true) via distinct Tray IDs.
    append_command(
        &commands_path,
        &json!({ "action": "tray_click", "menu_id": "TOGGLE_DISABLE" }),
    );
    let standby = wait_for_event(&events_path, Duration::from_secs(2), |v| {
        v["event"] == "lifecycle" && v["enabled"] == json!(false)
    })
    .await;
    assert_eq!(standby["pill_visible"], json!(false));
    assert_eq!(standby["overlay_count"], json!(0));
    assert_eq!(standby["has_approval"], json!(false));

    let state_standby = transport
        .request("surface.query_state", Some(&scope), json!({}))
        .await
        .expect("query state in standby");
    assert_eq!(state_standby["enabled"], json!(false));
    assert!(state_standby["excluded_window_ids"]
        .as_array()
        .is_some_and(Vec::is_empty));

    append_command(
        &commands_path,
        &json!({ "action": "tray_click", "menu_id": "TOGGLE_ENABLE" }),
    );
    let reenabled = wait_for_event(&events_path, Duration::from_secs(2), |v| {
        v["event"] == "lifecycle" && v["enabled"] == json!(true) && v["patch_revision"] == json!(3)
    })
    .await;
    assert_eq!(reenabled["enabled"], json!(true));
    assert_eq!(
        toggle_cb.calls(),
        vec![
            ("agistack.opensky".to_owned(), false, Some(1)),
            ("agistack.opensky".to_owned(), true, Some(2)),
        ]
    );

    // 6. Clean Shutdown exits child process with status 0.
    let proc_handle = spawner.last_handle().expect("spawned handle");
    supervisor.shutdown().await;
    let shutdown_ev = wait_for_event(&events_path, Duration::from_secs(2), |v| {
        v["event"] == "shutdown"
    })
    .await;
    assert_eq!(shutdown_ev["reason"], json!("host_exit"));

    let exit_code = tokio::time::timeout(Duration::from_secs(2), proc_handle.wait_exit())
        .await
        .expect("wait exit")
        .expect("wait exit ok");
    assert_eq!(exit_code, Some(0));
}

#[tokio::test]
async fn auto_backend_rejects_fake_control_flags() {
    let binary = resolve_opensky_ui_binary();
    let status = tokio::process::Command::new(&binary)
        .args(["--backend", "auto", "--fake-commands", "/tmp/unused.jsonl"])
        .status()
        .await
        .expect("spawn agistack-opensky-ui");
    assert!(!status.success());
}

#[cfg(target_os = "linux")]
struct HeadlessAutoSpawner;

#[cfg(target_os = "linux")]
#[async_trait]
impl CompanionSpawner for HeadlessAutoSpawner {
    async fn spawn(
        &self,
        request: CompanionSpawnRequest,
    ) -> Result<Arc<dyn CompanionProcessHandle>, String> {
        let mut cmd = build_companion_command(&request.program_path);
        cmd.env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS");

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", request.program_path.display()))?;
        let pid = child.id();

        if let Some(mut stdin) = child.stdin.take() {
            let mut line = serde_json::to_string(&request.bootstrap)
                .map_err(|e| format!("serialize bootstrap: {e}"))?;
            line.push('\n');
            let res = stdin.write_all(line.as_bytes()).await;
            line.zeroize();
            res.map_err(|e| format!("write bootstrap pipe: {e}"))?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("flush bootstrap pipe: {e}"))?;
            let _ = stdin.shutdown().await;
            drop(stdin);
        }

        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                _ = &mut kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await.map(|s| s.code()).map_err(|e| e.to_string())
                }
                res = child.wait() => res.map(|s| s.code()).map_err(|e| e.to_string()),
            };
            let _ = exit_tx.send(Some(outcome));
        });

        Ok(Arc::new(SpawnedFakeUiProcess {
            pid,
            exit_rx,
            kill_tx: StdMutex::new(Some(kill_tx)),
        }))
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn auto_backend_fails_closed_immediately_on_consent_prompt() {
    let binary = resolve_opensky_ui_binary();
    let dir = tempfile::tempdir().expect("tempdir");
    let arbiter = Arc::new(DesktopHardwareArbiter::new());
    let consent = Arc::new(ConsentTokenRegistry::new());
    let hud_exclusion = Arc::new(HudExclusionRegistry::new());
    let aux_bridge: Arc<dyn SurfaceBridgeTransport> = Arc::new(FakeSurfaceBridge::new());

    // Spawns default `--backend auto` in a headless display environment
    // (DISPLAY / WAYLAND_DISPLAY cleared) so approval=false must fail closed.
    let supervisor = NativeSurfaceSupervisor::new_with_spawner(
        dir.path().to_path_buf(),
        Arc::clone(&arbiter),
        Arc::clone(&consent),
        Arc::clone(&hud_exclusion),
        Arc::clone(&aux_bridge),
        Arc::new(HeadlessAutoSpawner),
        SupervisorConfig::default(),
    );
    let transport = NativeSurfaceTransport::new(Arc::clone(&supervisor), Arc::clone(&aux_bridge));
    let scope = DesktopLeaseScope {
        plugin_id: "agistack.opensky".into(),
        generation: 1,
        lease_id: "e2e-auto-lease".into(),
    };

    supervisor
        .on_plugin_activated(
            "agistack.opensky",
            1,
            binary,
            "sha256-auto-test".into(),
            "en".into(),
        )
        .await
        .expect("spawn and handshake real agistack-opensky-ui in auto mode");

    let started = Instant::now();
    let verdict = transport
        .request(
            "consent.request",
            Some(&scope),
            json!({
                "title": "Confirm Click",
                "summary": "Click dangerous button",
                "action_kind": "click",
                "request_hash": "hash-auto-1",
                "timeout_ms": 30000,
                "requires_scroll": false
            }),
        )
        .await
        .expect("consent.request must resolve immediately");
    assert_eq!(verdict["approved"], json!(false));
    assert_eq!(verdict["reason"], json!("confirmation_unavailable"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "unavailable approval backend must fail closed immediately, took {:?}",
        started.elapsed()
    );

    supervisor.shutdown().await;
}
