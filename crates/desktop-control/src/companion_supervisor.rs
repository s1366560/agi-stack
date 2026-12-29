//! Generic, zero-privilege [`NativeSurfaceSupervisor`] managing a desktop-singleton
//! native UI companion process, authenticated local IPC handshake, Standby mode,
//! Drain-Then-Swap parallel upgrades, fast-path emergency stop, and bounded crash
//! recovery.
//!
//! Strictly plugin-agnostic: zero hardcoded plugin IDs or domain routes.

use std::any::Any;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use agistack_desktop_surface_protocol::{HostToUiMessage, ShutdownReason, SurfaceIpcListener};
use async_trait::async_trait;
use tokio::sync::{broadcast, Mutex as AsyncMutex, Notify};

use crate::arbiter::DesktopHardwareArbiter;
use crate::bridge_client::{SurfaceBridgeNotification, SurfaceBridgeTransport};
pub use crate::companion_process::{
    build_companion_command, CompanionProcessHandle, CompanionSpawnRequest, CompanionSpawner,
    OsCompanionSpawner, COMPANION_ALLOWED_ENV_VARS,
};
use crate::companion_supervisor_state::{
    cancel_consents_matching, update_snapshot_active, CompanionProgramSpec, SupervisorState,
};
use crate::consent::ConsentTokenRegistry;
use crate::driver::DesktopNativeDriver;
use crate::hud_exclusion::HudExclusionRegistry;

const NOTIFICATION_BUFFER: usize = 256;
pub(crate) const AUX_BRIDGE_NOTIFY_TIMEOUT: Duration = Duration::from_millis(500);

/// Scoped Host toggle callback invoked when the native companion sends
/// `UiToHostMessage::TogglePlugin`. Strictly pinned to the companion's bound
/// plugin ID inside [`NativeSurfaceSupervisor`].
#[async_trait]
pub trait CompanionToggleCallback: Send + Sync {
    async fn toggle_bound_plugin(
        &self,
        plugin_id: &str,
        enabled: bool,
        expected_patch_revision: Option<u64>,
    ) -> Result<Option<u64>, String>;

    /// Returns the live profile `patch_revision` so stale CAS rejections can
    /// refresh `LifecycleSnapshot.patch_revision` for the user's next click.
    async fn current_patch_revision(&self) -> Option<u64> {
        None
    }
}

/// Tunable timeouts and crash-restart budgets for [`NativeSurfaceSupervisor`].
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub handshake_timeout: Duration,
    pub shutdown_grace: Duration,
    pub max_restarts: usize,
    pub restart_window: Duration,
    pub restart_backoff: Vec<Duration>,
    pub min_consent_settle: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(5),
            shutdown_grace: Duration::from_secs(2),
            max_restarts: 3,
            restart_window: Duration::from_secs(300),
            restart_backoff: vec![
                Duration::from_millis(200),
                Duration::from_millis(800),
                Duration::from_secs(2),
            ],
            min_consent_settle: Duration::from_millis(400),
        }
    }
}

/// Generic Host supervisor owning the authenticated local IPC listener,
/// desktop-singleton companion lease, Standby mode, Drain-Then-Swap parallel
/// upgrades, fast-path emergency stop, and bounded crash recovery.
pub struct NativeSurfaceSupervisor {
    pub(crate) data_dir: PathBuf,
    pub(crate) arbiter: Arc<DesktopHardwareArbiter>,
    pub(crate) consent: Arc<ConsentTokenRegistry>,
    pub(crate) hud_exclusion: Arc<HudExclusionRegistry>,
    pub(crate) aux_bridge: Arc<dyn SurfaceBridgeTransport>,
    pub(crate) driver: StdMutex<Option<Arc<dyn DesktopNativeDriver>>>,
    pub(crate) audio_stop_callback: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pub(crate) toggle_callback: StdMutex<Option<Arc<dyn CompanionToggleCallback>>>,
    pub(crate) spawner: Arc<dyn CompanionSpawner>,
    pub(crate) config: SupervisorConfig,
    pub(crate) listener: StdMutex<Option<Arc<SurfaceIpcListener>>>,
    pub(crate) state: StdMutex<SupervisorState>,
    pub(crate) lifecycle_lock: AsyncMutex<()>,
    pub(crate) notifications: broadcast::Sender<SurfaceBridgeNotification>,
    pub(crate) shutdown_notify: Notify,
    pub(crate) recovery_abort_seq: AtomicU64,
    pub(crate) next_session_id: AtomicU64,
    pub(crate) next_clear_seq: AtomicU64,
}

impl NativeSurfaceSupervisor {
    /// Creates a new supervisor backed by [`OsCompanionSpawner`] and default
    /// crash-recovery budgets (`3` restarts per `300 s`).
    pub fn new(
        data_dir: PathBuf,
        arbiter: Arc<DesktopHardwareArbiter>,
        consent: Arc<ConsentTokenRegistry>,
        hud_exclusion: Arc<HudExclusionRegistry>,
        aux_bridge: Arc<dyn SurfaceBridgeTransport>,
    ) -> Arc<Self> {
        Self::new_with_spawner(
            data_dir,
            arbiter,
            consent,
            hud_exclusion,
            aux_bridge,
            Arc::new(OsCompanionSpawner::new()),
            SupervisorConfig::default(),
        )
    }

    /// Creates a supervisor with a custom [`CompanionSpawner`] and [`SupervisorConfig`].
    pub fn new_with_spawner(
        data_dir: PathBuf,
        arbiter: Arc<DesktopHardwareArbiter>,
        consent: Arc<ConsentTokenRegistry>,
        hud_exclusion: Arc<HudExclusionRegistry>,
        aux_bridge: Arc<dyn SurfaceBridgeTransport>,
        spawner: Arc<dyn CompanionSpawner>,
        config: SupervisorConfig,
    ) -> Arc<Self> {
        let (notifications, _) = broadcast::channel(NOTIFICATION_BUFFER);
        Arc::new(Self {
            data_dir,
            arbiter,
            consent,
            hud_exclusion,
            aux_bridge,
            driver: StdMutex::new(None),
            audio_stop_callback: StdMutex::new(None),
            toggle_callback: StdMutex::new(None),
            spawner,
            config,
            listener: StdMutex::new(None),
            state: StdMutex::new(SupervisorState::default()),
            lifecycle_lock: AsyncMutex::new(()),
            notifications,
            shutdown_notify: Notify::new(),
            recovery_abort_seq: AtomicU64::new(0),
            next_session_id: AtomicU64::new(0),
            next_clear_seq: AtomicU64::new(0),
        })
    }

    /// Attaches the scoped [`CompanionToggleCallback`] invoked on `TogglePlugin`.
    pub fn attach_toggle_callback(&self, cb: Arc<dyn CompanionToggleCallback>) {
        *self
            .toggle_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    /// Attaches the [`DesktopNativeDriver`] so emergency stops and unexpected
    /// companion crashes immediately release held physical modifiers.
    pub fn attach_driver(&self, driver: Arc<dyn DesktopNativeDriver>) {
        *self.driver.lock().unwrap_or_else(|e| e.into_inner()) = Some(driver);
    }

    /// Attaches a synchronous callback that immediately stops native microphone
    /// capture, flushes persistent speaker output, and releases `PlaybackEchoGate`
    /// on `EmergencyStop` or unexpected companion crash.
    pub fn attach_audio_stop_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self
            .audio_stop_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    pub(crate) fn stop_native_audio_now(&self) {
        let cb = self
            .audio_stop_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// Updates the Host profile `patch_revision` reflected in `LifecycleSnapshot`.
    pub fn set_patch_revision(&self, revision: Option<u64>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.patch_revision = revision;
        if let Some(snap) = st.snapshot.as_mut() {
            snap.patch_revision = revision;
        }
    }

    pub fn is_connected(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_session
            .is_some()
    }

    pub fn has_active_lease(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bound_plugin_id
            .is_some()
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<SurfaceBridgeNotification> {
        self.notifications.subscribe()
    }

    pub(crate) fn notification_sender(&self) -> broadcast::Sender<SurfaceBridgeNotification> {
        self.notifications.clone()
    }

    /// Cancels any in-flight crash-recovery sleep or handshake for `plugin_id`
    /// without blocking on `lifecycle_lock`.
    pub(crate) fn cancel_recovery_for_plugin(&self, plugin_id: &str) {
        let should_notify = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.bound_plugin_id.as_deref() == Some(plugin_id) {
                self.recovery_abort_seq.fetch_add(1, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        if should_notify {
            self.shutdown_notify.notify_waiters();
        }
    }

    /// Activates or upgrades the native companion for `plugin_id`.
    ///
    /// Enforces the desktop-singleton companion lease (`surface_already_claimed`
    /// for a second plugin) and implements Case A immediate swap vs. Case B
    /// Drain-Then-Swap when an Approval Card is open under an older generation.
    pub async fn on_plugin_activated(
        self: &Arc<Self>,
        plugin_id: &str,
        generation: u64,
        program_path: PathBuf,
        program_sha256: String,
        locale: String,
    ) -> Result<(), String> {
        self.on_plugin_activated_with_guard(
            plugin_id,
            generation,
            program_path,
            program_sha256,
            locale,
            None,
        )
        .await
    }

    /// Like [`Self::on_plugin_activated`], retaining an opaque artifact guard
    /// (such as `Arc<Program>`) for the companion binary's lifetime.
    pub async fn on_plugin_activated_with_guard(
        self: &Arc<Self>,
        plugin_id: &str,
        generation: u64,
        program_path: PathBuf,
        program_sha256: String,
        locale: String,
        artifact_guard: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Result<(), String> {
        self.cancel_recovery_for_plugin(plugin_id);
        let _lifecycle = self.lifecycle_lock.lock().await;
        let spec = CompanionProgramSpec {
            plugin_id: plugin_id.to_owned(),
            generation,
            program_path,
            program_sha256,
            locale,
            _artifact_guard: artifact_guard,
        };

        enum Action {
            FreshClaim,
            ReuseLiveSession,
            DeferSwapForOpenApproval,
            ImmediateReplace,
            RespawnOwned,
        }

        let action = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutting_down {
                return Err("native surface supervisor is shutting down".into());
            }
            match st.bound_plugin_id.as_deref() {
                Some(existing) if existing != plugin_id => {
                    return Err(format!(
                        "surface_already_claimed: native surface companion is owned by '{existing}'"
                    ));
                }
                None => {
                    st.bound_plugin_id = Some(plugin_id.to_owned());
                    st.restart_timestamps.clear();
                    Action::FreshClaim
                }
                Some(_) if st.active_session.is_none() => {
                    st.restart_timestamps.clear();
                    Action::RespawnOwned
                }
                Some(_)
                    if st
                        .active_program
                        .as_ref()
                        .is_some_and(|cur| cur.program_sha256 == spec.program_sha256) =>
                {
                    st.pending_replacement = None;
                    st.enabled = true;
                    st.active_program = Some(spec.clone());
                    let snap = update_snapshot_active(&mut st, &spec);
                    if let Some(session) = st.active_session.as_ref() {
                        session
                            .outbound
                            .push(HostToUiMessage::LifecycleSnapshot(snap));
                    }
                    Action::ReuseLiveSession
                }
                Some(_) => {
                    let has_open_old_approval = st
                        .pending_consents
                        .values()
                        .any(|c| c.plugin_id == plugin_id && c.generation != generation);
                    if has_open_old_approval {
                        // Keep V1 companion + snapshot intact until G1 drains.
                        st.pending_replacement = Some(spec.clone());
                        st.enabled = true;
                        Action::DeferSwapForOpenApproval
                    } else {
                        st.pending_replacement = None;
                        Action::ImmediateReplace
                    }
                }
            }
        };

        match action {
            Action::ReuseLiveSession | Action::DeferSwapForOpenApproval => Ok(()),
            Action::ImmediateReplace => {
                self.teardown_session(Some(ShutdownReason::Replaced)).await;
                self.hud_exclusion.clear();
                if let Err(err) = self.spawn_and_handshake(spec, true, None).await {
                    self.notify_aux_lifecycle(false).await;
                    return Err(err);
                }
                Ok(())
            }
            Action::FreshClaim => {
                if let Err(err) = self.spawn_and_handshake(spec, true, None).await {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.clear_bound_lease();
                    return Err(err);
                }
                Ok(())
            }
            Action::RespawnOwned => {
                if let Err(err) = self.spawn_and_handshake(spec, true, None).await {
                    self.notify_aux_lifecycle(false).await;
                    return Err(err);
                }
                Ok(())
            }
        }
    }

    /// Executes any deferred Drain-Then-Swap replacement queued when an older
    /// generation's Approval Card was open, without bumping `DesktopEpoch`.
    pub async fn on_plugin_generation_released(self: &Arc<Self>, plugin_id: &str, generation: u64) {
        let _lifecycle = self.lifecycle_lock.lock().await;
        let replacement = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutting_down || st.bound_plugin_id.as_deref() != Some(plugin_id) {
                return;
            }
            cancel_consents_matching(
                &mut st,
                Some((plugin_id, Some(generation))),
                "generation_released",
            );
            let still_open_older = st.pending_consents.values().any(|c| {
                c.plugin_id == plugin_id
                    && st
                        .pending_replacement
                        .as_ref()
                        .is_some_and(|next| c.generation != next.generation)
            });
            if still_open_older {
                return;
            }
            st.pending_replacement.take().map(|spec| (spec, st.enabled))
        };

        if let Some((next_spec, enabled)) = replacement {
            self.teardown_session(Some(ShutdownReason::Replaced)).await;
            self.hud_exclusion.clear();
            if let Err(err) = self.spawn_and_handshake(next_spec, enabled, None).await {
                tracing::warn!(plugin_id, generation, error = %err, "deferred companion swap failed");
                self.notify_aux_lifecycle(false).await;
            }
        }
    }

    /// Transitions a live companion into Standby mode (`enabled = false`),
    /// clearing HUD exclusion handles while keeping the native Tray alive.
    ///
    /// Boot-Time Standby Policy: if no companion is currently running for
    /// `plugin_id`, this never spawns a companion (and releases any stranded
    /// dead lease after exhausted crash restarts).
    pub async fn on_plugin_disabled(&self, plugin_id: &str) {
        self.cancel_recovery_for_plugin(plugin_id);
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.apply_standby_locked(plugin_id, None).await;
    }

    pub(crate) async fn apply_standby_with_revision(
        &self,
        plugin_id: &str,
        next_revision: Option<u64>,
    ) {
        self.cancel_recovery_for_plugin(plugin_id);
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.apply_standby_locked(plugin_id, next_revision).await;
    }

    async fn apply_standby_locked(&self, plugin_id: &str, next_revision: Option<u64>) {
        use crate::companion_supervisor_state::{transition_to_standby, StandbyTransition};
        let outcome = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            transition_to_standby(&mut st, plugin_id, next_revision)
        };
        match outcome {
            StandbyTransition::Noop => {}
            StandbyTransition::EnteredStandby => {
                self.consent.revoke_plugin(plugin_id);
                self.hud_exclusion.clear();
            }
            StandbyTransition::ReleasedDeadLease => {
                self.consent.revoke_plugin(plugin_id);
                self.hud_exclusion.clear();
                self.notify_aux_lifecycle(false).await;
            }
        }
    }
}
