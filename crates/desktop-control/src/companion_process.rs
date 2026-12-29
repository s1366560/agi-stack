//! Zero-privilege OS process spawning, strict environment allowlisting,
//! bootstrap stdin secret delivery, and parent-death containment for native
//! desktop UI companions.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_desktop_surface_protocol::BootstrapConfig;
use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::sync::{oneshot, watch};
use zeroize::Zeroize;

const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// Strict OS display/locale environment allowlist forwarded to native UI
/// companion processes. Host credentials (`AGISTACK_IPC_SECRET`, LLM keys,
/// vault keys, surface bridge tokens) are NEVER forwarded.
pub const COMPANION_ALLOWED_ENV_VARS: &[&str] = &[
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "LANG",
    "LC_ALL",
    "HOME",
    "USER",
    "SYSTEMROOT",
    "APPDATA",
    "LOCALAPPDATA",
];

/// Spawn request handed to [`CompanionSpawner::spawn`].
#[derive(Debug, Clone)]
pub struct CompanionSpawnRequest {
    pub plugin_id: String,
    pub generation: u64,
    pub program_path: PathBuf,
    pub program_sha256: String,
    pub bootstrap: BootstrapConfig,
}

/// Running companion process handle owned by [`crate::NativeSurfaceSupervisor`].
#[async_trait]
pub trait CompanionProcessHandle: Send + Sync {
    fn pid(&self) -> Option<u32>;
    async fn wait_exit(&self) -> Result<Option<i32>, String>;
    async fn terminate(&self) -> Result<(), String>;
}

/// Pluggable companion process launcher.
///
/// Production uses [`OsCompanionSpawner`]; tests inject an in-process mock
/// connecting over real [`agistack_desktop_surface_protocol::SurfaceIpcStream`].
#[async_trait]
pub trait CompanionSpawner: Send + Sync {
    async fn spawn(
        &self,
        request: CompanionSpawnRequest,
    ) -> Result<Arc<dyn CompanionProcessHandle>, String>;
}

/// Builds a clean `tokio::process::Command` with `env_clear()`, strictly
/// allowlisted OS display/locale variables, piped stdin, and null stdout/stderr.
pub fn build_companion_command(program_path: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program_path);
    cmd.env_clear();
    for &key in COMPANION_ALLOWED_ENV_VARS {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

#[cfg(windows)]
mod win_job {
    use std::io;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub(super) struct JobObjectGuard(HANDLE);

    // SAFETY: Win32 Job Object kernel handles are thread-safe OS objects.
    unsafe impl Send for JobObjectGuard {}
    unsafe impl Sync for JobObjectGuard {}

    impl JobObjectGuard {
        pub(super) fn create_kill_on_close() -> Result<Self, String> {
            // SAFETY: null security attributes and null name create an anonymous Job Object.
            let handle = unsafe { CreateJobObjectW(null_mut(), null_mut()) };
            if handle.is_null() {
                return Err(format!(
                    "CreateJobObjectW failed: {}",
                    io::Error::last_os_error()
                ));
            }
            let guard = Self(handle);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is validly initialized for `JobObjectExtendedLimitInformation`.
            let ok = unsafe {
                SetInformationJobObject(
                    guard.0,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(format!(
                    "SetInformationJobObject failed: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(guard)
        }

        pub(super) fn assign_process(&self, process_handle: HANDLE) -> Result<(), String> {
            // SAFETY: both `self.0` and `process_handle` are valid live kernel handles.
            let ok = unsafe { AssignProcessToJobObject(self.0, process_handle) };
            if ok == 0 {
                return Err(format!(
                    "AssignProcessToJobObject failed: {}",
                    io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }

    impl Drop for JobObjectGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by this guard.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
}

struct OsCompanionProcess {
    pid: Option<u32>,
    exit_rx: watch::Receiver<Option<Result<Option<i32>, String>>>,
    kill_tx: StdMutex<Option<oneshot::Sender<()>>>,
}

impl Drop for OsCompanionProcess {
    fn drop(&mut self) {
        if let Some(tx) = self
            .kill_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
    }
}

#[async_trait]
impl CompanionProcessHandle for OsCompanionProcess {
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
                .map_err(|_| "companion process monitor closed".to_string())?;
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
        let _ = tokio::time::timeout(KILL_REAP_TIMEOUT, self.wait_exit()).await;
        Ok(())
    }
}

/// Default production [`CompanionSpawner`] applying OS process containment:
/// - `env_clear()` + [`COMPANION_ALLOWED_ENV_VARS`]
/// - Single UTF-8 JSON [`BootstrapConfig`] line over stdin pipe (then closed + zeroized)
/// - Unix `setsid()` + Linux `PR_SET_PDEATHSIG(SIGKILL)` with parent-exit race check
/// - Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) attached before bootstrap delivery
#[derive(Debug, Default)]
pub struct OsCompanionSpawner;

impl OsCompanionSpawner {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CompanionSpawner for OsCompanionSpawner {
    async fn spawn(
        &self,
        request: CompanionSpawnRequest,
    ) -> Result<Arc<dyn CompanionProcessHandle>, String> {
        let mut cmd = build_companion_command(&request.program_path);

        #[cfg(unix)]
        {
            let parent_pid = std::process::id();
            // SAFETY: `setsid`, `prctl(PR_SET_PDEATHSIG, SIGKILL)`, `getppid`, and `_exit`
            // are async-signal-safe OS syscalls with no heap allocations.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        let rc = libc::prctl(
                            libc::PR_SET_PDEATHSIG,
                            libc::SIGKILL as libc::c_ulong,
                            0 as libc::c_ulong,
                            0 as libc::c_ulong,
                            0 as libc::c_ulong,
                        );
                        if rc != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        if libc::getppid() as u32 != parent_pid {
                            libc::_exit(1);
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = parent_pid;
                    Ok(())
                });
            }
        }

        #[cfg(windows)]
        let job_guard = {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
            win_job::JobObjectGuard::create_kill_on_close()?
        };

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to spawn native companion '{}': {e}",
                request.program_path.display()
            )
        })?;

        #[cfg(windows)]
        {
            if let Some(raw_handle) = child.raw_handle() {
                if let Err(err) = job_guard.assign_process(raw_handle) {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    return Err(err);
                }
            }
        }

        let pid = child.id();

        // Deliver BootstrapConfig JSON line over stdin pipe, then close write end and zeroize.
        if let Some(mut stdin) = child.stdin.take() {
            let mut payload = serde_json::to_string(&request.bootstrap)
                .map_err(|e| format!("failed to serialize companion bootstrap config: {e}"))?;
            payload.push('\n');
            let write_res = stdin.write_all(payload.as_bytes()).await;
            payload.zeroize();
            let flush_res = match write_res {
                Ok(()) => stdin.flush().await,
                Err(e) => Err(e),
            };
            let _ = stdin.shutdown().await;
            drop(stdin);
            if let Err(err) = flush_res {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(format!("failed writing companion bootstrap pipe: {err}"));
            }
        }

        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let (exit_tx, exit_rx) = watch::channel(None);

        tokio::spawn(async move {
            #[cfg(windows)]
            let _keep_job_alive = job_guard;

            let outcome = tokio::select! {
                biased;
                _ = &mut kill_rx => {
                    let _ = child.start_kill();
                    match tokio::time::timeout(KILL_REAP_TIMEOUT, child.wait()).await {
                        Ok(Ok(status)) => Ok(status.code()),
                        Ok(Err(e)) => Err(format!("failed awaiting killed companion: {e}")),
                        Err(_) => Err("timed out reaping killed companion".into()),
                    }
                }
                res = child.wait() => {
                    res.map(|s| s.code())
                        .map_err(|e| format!("failed waiting for companion exit: {e}"))
                }
            };
            let _ = exit_tx.send(Some(outcome));
        });

        Ok(Arc::new(OsCompanionProcess {
            pid,
            exit_rx,
            kill_tx: StdMutex::new(Some(kill_tx)),
        }))
    }
}
