//! Handshake, teardown, HUD/consent RPC operations, and aux-bridge lifecycle
//! notifications for [`NativeSurfaceSupervisor`].

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agistack_desktop_surface_protocol::{
    generate_nonce_hex, read_frame_optional, verify_nonce_constant_time, write_frame,
    BootstrapConfig, CoalescingOutboundQueue, HostToUiMessage, HudMode, ShutdownReason,
    SurfaceIpcListener, UiToHostMessage, OUTBOUND_QUEUE_CAPACITY, PROTOCOL_VERSION,
};
use agistack_runtime::{DesktopConsentProposal, DesktopLeaseScope};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::companion_process::CompanionSpawnRequest;
use crate::companion_supervisor::{NativeSurfaceSupervisor, AUX_BRIDGE_NOTIFY_TIMEOUT};
use crate::companion_supervisor_io::{run_reader_loop, run_session_watcher, run_writer_loop};
use crate::companion_supervisor_state::{
    build_hud_snapshot, build_query_state_json, build_standby_snapshot, cancel_consents_matching,
    handshake_timeout_err, update_snapshot_active, ActiveCompanionSession, CompanionProgramSpec,
    PendingConsentEntry,
};

const MIN_CONSENT_TIMEOUT_MS: u64 = 1_000;
const MAX_CONSENT_TIMEOUT_MS: u64 = 120_000;

struct PreparedCompanion {
    process: Arc<dyn crate::companion_process::CompanionProcessHandle>,
    stream: agistack_desktop_surface_protocol::SurfaceIpcStream,
    capabilities: agistack_desktop_surface_protocol::UiSurfaceCapabilities,
}

impl NativeSurfaceSupervisor {
    async fn spawn_and_await_hello(
        self: &Arc<Self>,
        spec: &CompanionProgramSpec,
        initial_enabled: bool,
        cancel_if_seq_changed: Option<u64>,
    ) -> Result<PreparedCompanion, String> {
        let listener = self.ensure_listener()?;
        let nonce =
            generate_nonce_hex().map_err(|e| format!("nonce generation failed: {e}"))?;
        let bootstrap = BootstrapConfig {
            protocol_version: PROTOCOL_VERSION,
            endpoint: listener.endpoint().to_owned(),
            nonce: nonce.clone(),
            plugin_id: spec.plugin_id.clone(),
            locale: spec.locale.clone(),
            initial_enabled,
        };
        let process = self
            .spawner
            .spawn(CompanionSpawnRequest {
                plugin_id: spec.plugin_id.clone(),
                generation: spec.generation,
                program_path: spec.program_path.clone(),
                program_sha256: spec.program_sha256.clone(),
                bootstrap,
            })
            .await?;

        let deadline = tokio::time::Instant::now() + self.config.handshake_timeout;
        let mut saw_bad_nonce = false;
        let (stream, capabilities) = loop {
            let cancel = self.shutdown_notify.notified();
            tokio::pin!(cancel);
            cancel.as_mut().enable();
            if cancel_if_seq_changed
                .is_some_and(|seq| self.recovery_abort_seq.load(Ordering::SeqCst) != seq)
            {
                let _ = process.terminate().await;
                return Err("companion_recovery_cancelled".into());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let _ = process.terminate().await;
                return Err(handshake_timeout_err(saw_bad_nonce));
            }
            tokio::select! {
                biased;
                _ = &mut cancel, if cancel_if_seq_changed.is_some() => {
                    if cancel_if_seq_changed
                        .is_some_and(|seq| self.recovery_abort_seq.load(Ordering::SeqCst) != seq)
                    {
                        let _ = process.terminate().await;
                        return Err("companion_recovery_cancelled".into());
                    }
                }
                exit = process.wait_exit() => {
                    return Err(if saw_bad_nonce {
                        "companion_auth_failed: rejected invalid handshake nonce".into()
                    } else {
                        format!("companion_exited_during_handshake: {exit:?}")
                    });
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = process.terminate().await;
                    return Err(handshake_timeout_err(saw_bad_nonce));
                }
                accepted = listener.accept() => {
                    let Ok(mut candidate) = accepted else { continue; };
                    let first = tokio::time::timeout(
                        remaining.min(Duration::from_secs(2)),
                        read_frame_optional::<_, UiToHostMessage>(&mut candidate),
                    )
                    .await;
                    match first {
                        Ok(Ok(Some(UiToHostMessage::Hello {
                            protocol_version,
                            nonce: peer_nonce,
                            capabilities,
                            ..
                        }))) if protocol_version == PROTOCOL_VERSION
                            && verify_nonce_constant_time(&nonce, &peer_nonce) =>
                        {
                            break (candidate, capabilities);
                        }
                        Ok(Ok(Some(UiToHostMessage::Hello { .. }))) => {
                            saw_bad_nonce = true;
                            tracing::warn!(
                                plugin_id = %spec.plugin_id,
                                "rejected native companion Hello with invalid nonce or protocol version"
                            );
                            drop(candidate);
                        }
                        _ => drop(candidate),
                    }
                }
            }
        };

        Ok(PreparedCompanion {
            process,
            stream,
            capabilities,
        })
    }

    async fn finish_welcome_and_attach(
        self: &Arc<Self>,
        prepared: PreparedCompanion,
        spec: CompanionProgramSpec,
        initial_enabled: bool,
    ) -> Result<(), String> {
        let PreparedCompanion {
            process,
            mut stream,
            capabilities,
        } = prepared;
        let snapshot = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.enabled = initial_enabled;
            st.active_program = Some(spec.clone());
            if initial_enabled {
                update_snapshot_active(&mut st, &spec)
            } else {
                build_standby_snapshot(&mut st, &spec.plugin_id)
            }
        };

        let welcome = HostToUiMessage::Welcome {
            host_pid: std::process::id(),
            epoch: self.arbiter.current_epoch(),
            snapshot,
        };
        if let Err(err) = write_frame(&mut stream, &welcome).await {
            let _ = process.terminate().await;
            return Err(format!("failed sending Welcome to companion: {err}"));
        }

        let (reader, writer) = tokio::io::split(stream);
        let queue = CoalescingOutboundQueue::new(OUTBOUND_QUEUE_CAPACITY);
        let outbound = queue.sender();
        let session_id = self.next_session_id.fetch_add(1, Ordering::SeqCst) + 1;

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active_session = Some(ActiveCompanionSession {
                session_id,
                outbound,
                process: Arc::clone(&process),
                capabilities,
                expected_shutdown: false,
                reader_abort: None,
                writer_abort: None,
                watcher_abort: None,
            });
        }

        let (reader_done_tx, reader_done_rx) = oneshot::channel();
        let writer_handle = tokio::spawn(run_writer_loop(writer, queue)).abort_handle();
        let reader_handle = tokio::spawn(run_reader_loop(
            Arc::clone(self),
            session_id,
            reader,
            reader_done_tx,
        ))
        .abort_handle();
        let watcher_handle = tokio::spawn(run_session_watcher(
            Arc::clone(self),
            session_id,
            process,
            reader_done_rx,
        ))
        .abort_handle();

        let still_live = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(session) = st
                .active_session
                .as_mut()
                .filter(|s| s.session_id == session_id)
            {
                session.writer_abort = Some(writer_handle);
                session.reader_abort = Some(reader_handle);
                session.watcher_abort = Some(watcher_handle);
                true
            } else {
                // Session disconnected before handles were backfilled; abort I/O loops
                // so neither `run_writer_loop` nor its socket FD can leak.
                writer_handle.abort();
                reader_handle.abort();
                false
            }
        };

        if still_live {
            self.notify_aux_lifecycle(true).await;
        }
        Ok(())
    }

    pub(crate) fn spawn_and_handshake<'a>(
        self: &'a Arc<Self>,
        spec: CompanionProgramSpec,
        initial_enabled: bool,
        cancel_if_seq_changed: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let prepared = self
                .spawn_and_await_hello(&spec, initial_enabled, cancel_if_seq_changed)
                .await?;
            self.finish_welcome_and_attach(prepared, spec, initial_enabled)
                .await
        })
    }

    /// Pre-Welcome Handoff: spawn V2 and verify its nonce-authenticated `Hello`
    /// while V1 stays live (V2 has not bound OS hotkeys or tray yet). If V2 fails
    /// to start or handshake, V1 remains untouched with zero downtime. Once V2
    /// `Hello` succeeds, synchronously tear down V1 to release Win32/X11 hotkeys,
    /// then deliver `Welcome` to V2.
    pub(crate) async fn replace_with_pre_welcome_handoff(
        self: &Arc<Self>,
        spec: CompanionProgramSpec,
        initial_enabled: bool,
    ) -> Result<(), String> {
        let prepared = self
            .spawn_and_await_hello(&spec, initial_enabled, None)
            .await?;
        self.notify_aux_replacing(true).await;
        self.teardown_session(Some(ShutdownReason::Replaced)).await;
        self.hud_exclusion.clear();
        if let Err(err) = self
            .finish_welcome_and_attach(prepared, spec, initial_enabled)
            .await
        {
            self.notify_aux_lifecycle(false).await;
            return Err(err);
        }
        Ok(())
    }

    pub(crate) async fn teardown_session(&self, reason: Option<ShutdownReason>) {
        let session = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(mut session) = st.active_session.take() else {
                return;
            };
            session.expected_shutdown = true;
            if let Some(reason) = reason {
                session.outbound.push(HostToUiMessage::Shutdown { reason });
            }
            session.outbound.close();
            session
        };

        if let Some(watcher) = session.watcher_abort {
            watcher.abort();
        }
        if tokio::time::timeout(self.config.shutdown_grace, session.process.wait_exit())
            .await
            .is_err()
        {
            let _ = session.process.terminate().await;
        }
        if let Some(writer) = session.writer_abort {
            writer.abort();
        }
        if let Some(reader) = session.reader_abort {
            reader.abort();
        }
    }

    pub(crate) async fn notify_aux_lifecycle(&self, companion_alive: bool) {
        if !self.aux_bridge.is_connected() {
            return;
        }
        let _ = tokio::time::timeout(
            AUX_BRIDGE_NOTIFY_TIMEOUT,
            self.aux_bridge.request(
                "companion.lifecycle",
                None,
                json!({
                    "companion_alive": companion_alive,
                    "companion_replacing": false,
                }),
            ),
        )
        .await;
    }

    pub(crate) async fn notify_aux_replacing(&self, replacing: bool) {
        if !self.aux_bridge.is_connected() {
            return;
        }
        let _ = tokio::time::timeout(
            AUX_BRIDGE_NOTIFY_TIMEOUT,
            self.aux_bridge.request(
                "companion.lifecycle",
                None,
                json!({
                    "companion_alive": true,
                    "companion_replacing": replacing,
                }),
            ),
        )
        .await;
    }

    fn ensure_listener(&self) -> Result<Arc<SurfaceIpcListener>, String> {
        let mut guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Ok(Arc::clone(existing));
        }
        let bound = Arc::new(
            SurfaceIpcListener::bind(&self.data_dir, std::process::id())
                .map_err(|e| format!("failed binding surface IPC listener: {e}"))?,
        );
        *guard = Some(Arc::clone(&bound));
        Ok(bound)
    }

    pub(crate) fn send_for_plugin(
        &self,
        plugin_id: Option<&str>,
        msg: HostToUiMessage,
    ) -> Result<(), String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let bound = st
            .bound_plugin_id
            .as_deref()
            .ok_or_else(|| "desktop surface companion unavailable".to_string())?;
        if let Some(caller) = plugin_id {
            if caller != bound {
                return Err(format!(
                    "surface_already_claimed: native surface companion is owned by '{bound}'"
                ));
            }
        }
        if !st.enabled {
            return Err("companion_in_standby: plugin is disabled".into());
        }
        let session = st
            .active_session
            .as_ref()
            .ok_or_else(|| "native surface companion is not connected".to_string())?;
        session.outbound.push(msg);
        Ok(())
    }

    pub(crate) fn apply_hud_state(
        &self,
        plugin_id: Option<&str>,
        generation: u64,
        mode: HudMode,
        params: &Value,
    ) -> Result<(), String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let bound = st
            .bound_plugin_id
            .clone()
            .ok_or_else(|| "desktop surface companion unavailable".to_string())?;
        if let Some(caller) = plugin_id {
            if caller != bound {
                return Err(format!(
                    "surface_already_claimed: native surface companion is owned by '{bound}'"
                ));
            }
        }
        if !st.enabled {
            return Err("companion_in_standby: plugin is disabled".into());
        }
        let prev_hotkey = st.snapshot.as_ref().and_then(|s| s.hotkey.clone());
        let snap = build_hud_snapshot(
            bound,
            generation,
            mode,
            params,
            prev_hotkey,
            st.patch_revision,
        );
        st.snapshot = Some(snap.clone());
        let session = st
            .active_session
            .as_ref()
            .ok_or_else(|| "native surface companion is not connected".to_string())?;
        session
            .outbound
            .push(HostToUiMessage::LifecycleSnapshot(snap));
        Ok(())
    }

    pub(crate) fn remember_hotkey(&self, plugin_id: Option<&str>, accelerator: Option<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if plugin_id.is_some_and(|p| st.bound_plugin_id.as_deref() != Some(p)) {
            return;
        }
        if let Some(snap) = st.snapshot.as_mut() {
            snap.hotkey = accelerator;
        }
    }

    pub(crate) fn cancel_consents_for_scope(
        &self,
        scope: Option<&DesktopLeaseScope>,
        reason: &str,
    ) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let filter = scope.map(|s| (s.plugin_id.as_str(), Some(s.generation)));
        cancel_consents_matching(&mut st, filter, reason);
    }

    pub(crate) async fn request_consent(
        &self,
        scope: &DesktopLeaseScope,
        proposal: DesktopConsentProposal,
    ) -> Result<Value, String> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        let epoch_at_open = self.arbiter.current_epoch();
        let timeout_ms = proposal
            .timeout_ms
            .unwrap_or(30_000)
            .clamp(MIN_CONSENT_TIMEOUT_MS, MAX_CONSENT_TIMEOUT_MS);

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let bound = st
                .bound_plugin_id
                .as_deref()
                .ok_or_else(|| "desktop surface companion unavailable".to_string())?;
            if bound != scope.plugin_id {
                return Err(format!(
                    "surface_already_claimed: native surface companion is owned by '{bound}'"
                ));
            }
            if !st.enabled {
                return Err("companion_in_standby: plugin is disabled".into());
            }
            let outbound = st
                .active_session
                .as_ref()
                .map(|s| s.outbound.clone())
                .ok_or_else(|| "native surface companion is not connected".to_string())?;
            st.pending_consents.insert(
                request_id.clone(),
                PendingConsentEntry {
                    plugin_id: scope.plugin_id.clone(),
                    generation: scope.generation,
                    epoch_at_open,
                    opened_at: Instant::now(),
                    requires_scroll: proposal.requires_scroll,
                    tx,
                },
            );
            outbound.push(HostToUiMessage::ConsentPromptOpen {
                request_id: request_id.clone(),
                generation: scope.generation,
                title: proposal.title,
                summary: proposal.summary,
                action_kind: proposal.action_kind,
                preview_png_base64: proposal.preview_image_base64,
                requires_scroll: proposal.requires_scroll,
                timeout_ms,
            });
        }

        let mut drop_guard = crate::companion_supervisor_state::ConsentDropGuard {
            state: &self.state,
            request_id: request_id.clone(),
            armed: true,
        };
        let wait_res = tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await;
        drop_guard.armed = false;
        match wait_res {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err("companion consent prompt closed before verdict".to_string()),
            Err(_) => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.pending_consents.remove(&request_id).is_some() {
                    if let Some(session) = st.active_session.as_ref() {
                        session.outbound.push(HostToUiMessage::ConsentPromptClose {
                            request_id: request_id.clone(),
                            reason: "timeout".into(),
                        });
                    }
                }
                Ok(json!({ "approved": false, "reason": "timeout" }))
            }
        }
    }

    pub(crate) fn query_state_json(&self) -> Value {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        build_query_state_json(&st, &self.hud_exclusion, &self.consent)
    }
}
