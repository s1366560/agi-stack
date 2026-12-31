//! Shared DSH Computer Use execution engine combining provider registry,
//! durable permission store, per-session handle/held-input state, and operation hooks.
use agistack_automation_control::{
    Actor, AutomationReceipt, AutomationRequest, Device, Drain, NativeTicket, Refusal,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use agistack_cua_contracts::{
    CuaApplicationStateDto, CuaOperationPrepareEventDto, CuaOperationSubmitEventDto,
    CuaSystemInputConfigDto,
};
use serde_json::{json, Value};

use crate::dsh_protocol::{
    is_forbidden_app_target, method_requires_app_consent, validate_dsh_request, DshCuaError,
    DshCuaRequest, DshValidationPolicy, DEFAULT_MAX_CLICK_HOLD_MS,
};
use crate::permission_store::{
    CuaAccessOutcome, CuaAppDescriptor, CuaConsentChoice, CuaPermissionStore,
};
use crate::provider_registry::{CuaProvider, CuaProviderRegistry};
use crate::session_state::{CuaHeldInput, CuaSessionState};

/// Optional observer notified on `cua.operation.submit` and `cua.operation.prepare`.
pub trait CuaOperationObserver: Send + Sync {
    fn on_submit(&self, _event: CuaOperationSubmitEventDto) {}
    fn on_prepare(&self, _event: CuaOperationPrepareEventDto) {}
}

/// One tracker per raw call or entire QuickJS program. A dropped future cannot
/// erase a dispatch, and a later rejection cannot erase an earlier write.
#[derive(Default)]
pub struct CuaEffects {
    admission: OnceLock<Option<NativeTicket>>,
    pending: AtomicUsize,
    operation: tokio::sync::OnceCell<tokio::sync::OwnedRwLockReadGuard<()>>,
    pub(crate) permission: OnceLock<(&'static str, Value)>,
    wrote: AtomicBool,
    pub(crate) pause_for_app: bool,
}

impl CuaEffects {
    pub fn permission_required(&self) -> Option<&'static str> {
        self.permission.get().map(|p| p.0)
    }

    pub fn permission_target(&self) -> Option<&Value> {
        self.permission.get().map(|p| &p.1)
    }

    pub fn unconfirmed(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    pub fn may_have_written(&self) -> bool {
        self.unconfirmed() || self.wrote.load(Ordering::Acquire)
    }
}

/// Unified DSH Computer Use engine shared by `agistack.cua` and `agistack-cua-mcp`.
pub struct DshCuaEngine {
    pub device: Arc<Device>,
    pub registry: Arc<CuaProviderRegistry>,
    pub permissions: Arc<CuaPermissionStore>,
    pub sessions: Arc<CuaSessionState>,
    pub(crate) helper_bin: String,
    max_click_hold_ms: u64,
    unattended_consent: bool,
    observer: Option<Arc<dyn CuaOperationObserver>>,
}

impl Drain for DshCuaEngine {
    fn drain(&self) -> agistack_automation_control::Confirmation<'_> {
        Box::pin(async move {
            let mut confirmed = true;
            for id in self.sessions.input_owners() {
                if self.reset_session(&id).await.is_err() {
                    confirmed = false;
                }
            }
            confirmed
        })
    }
}

impl DshCuaEngine {
    pub fn new(
        registry: Arc<CuaProviderRegistry>,
        permissions: Arc<CuaPermissionStore>,
        helper_bin: impl Into<String>,
    ) -> Self {
        Self {
            registry,
            permissions,
            sessions: Arc::new(CuaSessionState::new()),
            device: Arc::default(),
            helper_bin: helper_bin.into(),
            max_click_hold_ms: DEFAULT_MAX_CLICK_HOLD_MS,
            unattended_consent: false,
            observer: None,
        }
    }

    #[must_use]
    pub fn with_max_click_hold_ms(mut self, ms: u64) -> Self {
        self.max_click_hold_ms = ms;
        self
    }

    #[must_use]
    pub fn with_unattended_consent(mut self, enabled: bool) -> Self {
        self.unattended_consent = enabled;
        self
    }

    #[must_use]
    pub fn with_observer(mut self, observer: Arc<dyn CuaOperationObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn validation_policy(&self) -> DshValidationPolicy {
        DshValidationPolicy {
            system_input_blocked: self.permissions.system_input_blocked(),
            max_click_hold_ms: self.max_click_hold_ms,
        }
    }

    /// Refresh through a normal audited read on demand. Listing the tools alone
    /// never starts a desktop process. Keep the static reference usable offline.
    pub async fn current_api_reference(&self, session_id: &str) -> String {
        let request = DshCuaRequest {
            method: "getCapabilities".into(),
            params: json!({}),
        };
        if self.execute(session_id, &request).await.is_err() {
            let policy = self.validation_policy();
            return format!("Native capabilities unavailable. General API documentation follows. Check getCapabilities before acting.\n{}",
                crate::api_reference_markdown(policy.system_input_blocked,policy.max_click_hold_ms));
        }
        self.api_reference()
    }

    pub fn api_reference(&self) -> String {
        crate::capabilities::reference(
            self.permissions.system_input_blocked(),
            self.max_click_hold_ms,
            self.registry.capabilities().as_ref(),
        )
    }

    pub fn system_input_config(&self) -> CuaSystemInputConfigDto {
        self.permissions.system_input_config()
    }

    pub fn set_system_input_blocked(
        &self,
        blocked: bool,
    ) -> Result<CuaSystemInputConfigDto, DshCuaError> {
        let cfg = self
            .permissions
            .set_system_input_blocked(blocked)
            .map_err(|e| DshCuaError::new("POLICY_READ_ONLY", e))?;
        Ok(cfg)
    }

    pub fn applications(&self) -> CuaApplicationStateDto {
        self.permissions.application_state()
    }

    pub fn revoke(&self, app_id: &str) -> Result<bool, DshCuaError> {
        let removed = self
            .permissions
            .revoke(app_id)
            .map_err(|e| DshCuaError::new("PERMISSION_STORE_ERROR", e))?;
        if removed {
            self.sessions.invalidate_app(app_id);
        }
        Ok(removed)
    }

    pub fn retry_approval(&self, app_id: &str) -> Result<bool, DshCuaError> {
        self.permissions
            .retry_approval(app_id)
            .map_err(|e| DshCuaError::new("PERMISSION_STORE_ERROR", e))
    }

    pub async fn application_icons(&self) -> BTreeMap<String, String> {
        let Some((_, provider)) = self.registry.current() else {
            return BTreeMap::new();
        };
        let state = self.permissions.application_state();
        let targets: Vec<String> = state
            .grants
            .into_iter()
            .chain(state.refusals)
            .filter_map(|g| g.icon_target.or(g.executable_path))
            .collect();
        if targets.is_empty() {
            return BTreeMap::new();
        }
        provider.application_icons(&targets).await
    }

    /// Execute one DSH CUA operation with full validation, consent gating,
    /// event emission, and session handle/held-input bookkeeping.
    /// Capture once, before an asynchronous script starts. Even a script that
    /// catches a pause error must not carry queued inputs across a resume.
    pub fn effects(&self) -> CuaEffects {
        CuaEffects {
            admission: OnceLock::from(self.device.native_ticket()),
            ..Default::default()
        }
    }

    pub fn control_status(&self, actor: &Actor) -> AutomationReceipt {
        let mut receipt = self.device.control.status(actor, true);
        receipt.blocked_by_other = self.device.interactive_paused();
        receipt
    }

    pub async fn change_control(
        &self,
        actor: Actor,
        command: AutomationRequest,
    ) -> Result<AutomationReceipt, Refusal> {
        let mut receipt = self
            .device
            .control
            .apply(actor, command, || async {
                let (native, browsers) = tokio::join!(
                    self.device.drain_native_including(self),
                    self.device.drain_browsers()
                );
                native && browsers
            })
            .await?;
        receipt.blocked_by_other = self.device.interactive_paused();
        Ok(receipt)
    }

    pub async fn execute(
        &self,
        session_id: &str,
        req: &DshCuaRequest,
    ) -> Result<Value, DshCuaError> {
        self.execute_tracked(session_id, req, &CuaEffects::default())
            .await
    }

    pub async fn execute_tracked(
        &self,
        session_id: &str,
        req: &DshCuaRequest,
        effects: &CuaEffects,
    ) -> Result<Value, DshCuaError> {
        // Hold one lease across every operation of a QuickJS invocation, including
        // gaps between calls. Nested calls must never queue behind a waiting writer.
        effects
            .operation
            .get_or_init(|| self.registry.operations.clone().read_owned())
            .await;
        if let Some(code) = effects.permission_required() {
            return Err(DshCuaError::new(code, "Desktop permission required").rejected());
        }
        if crate::method_is_mutating(&req.method)
            && req.method != "releaseHeldInputs"
            && self
                .registry
                .handoff
                .lock()
                .expect("helper handoff")
                .input_blocked
        {
            return Err(DshCuaError::new(
                "INPUT_RELEASE_UNCONFIRMED",
                "Verify held inputs and reset the session before continuing",
            )
            .rejected());
        }
        let result = if req.method == "waitForElement" {
            validate_dsh_request(req, self.validation_policy())?;
            self.wait_for_element(session_id, req, effects).await
        } else {
            self.execute_once(session_id, req, effects).await
        };
        if let Err(err) = &result {
            if err.code == "APP_CONSENT_REQUIRED" {
                effects.observe_app_consent(req);
            } else if matches!(
                err.code,
                "CUA_ACCESSIBILITY_REQUIRED" | "CUA_SCREEN_RECORDING_REQUIRED"
            ) {
                let _ = effects.permission.set((
                    err.code,
                    self.sessions.target(session_id, req).unwrap_or_default(),
                ));
            }
        }
        result
    }

    pub(crate) async fn execute_once(
        &self,
        session_id: &str,
        req: &DshCuaRequest,
        effects: &CuaEffects,
    ) -> Result<Value, DshCuaError> {
        let ticket = effects
            .admission
            .get_or_init(|| self.device.native_ticket());
        let _operation = self.sessions.begin_operation(session_id).await;
        if let Some(code) = effects.permission_required() {
            return Err(DshCuaError::new(code, "Desktop permission required").rejected());
        }
        let _permit = ticket
            .as_ref()
            .and_then(|revision| {
                self.device
                    .admit_native(revision, crate::method_is_mutating(&req.method))
            })
            .ok_or_else(|| {
                DshCuaError::new(
                    "AUTOMATION_PAUSED",
                    "Automatic input is paused or the request expired",
                )
                .rejected()
            })?;
        let policy = self.validation_policy();
        validate_dsh_request(req, policy)?;
        let (_, provider) = self.require_provider()?;
        let window_input = self
            .registry
            .capabilities()
            .is_some_and(|c| c.window_input());
        let canonical = window_input
            .then(|| crate::window_input::canonical(req))
            .flatten();
        let req = canonical.as_ref().unwrap_or(req);
        let _input =
            if window_input && crate::method_is_mutating(&req.method) && req.method != "getApp" {
                Some(self.sessions.input_serial.lock().await)
            } else {
                None
            };

        // Consent check & target resolution.
        let (app_id, app_name) = if req.method == "getApp" {
            let selector = req
                .params
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            self.ensure_helper_ready()?;
            self.enforce_consent(session_id, &selector, &selector)?;
            if self.registry.capabilities().is_none() {
                if let Some(value) = provider.initial_capabilities().await? {
                    let caps = crate::capabilities::Capabilities::from_response(&value)?;
                    self.registry
                        .update_capabilities(&provider, Some(caps), None);
                    self.enforce_consent(session_id, &selector, &selector)?;
                }
            }
            (Some(selector.clone()), Some(selector))
        } else if method_requires_app_consent(&req.method) {
            let handle_id = req
                .params
                .get("appHandle")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    DshCuaError::new(
                        "INVALID_PARAMS",
                        format!("{} requires appHandle", req.method),
                    )
                })?;
            let handle = self
                .sessions
                .lookup_handle(session_id, handle_id)
                .ok_or_else(|| {
                    DshCuaError::new(
                        "INVALID_APP_HANDLE",
                        format!("appHandle '{handle_id}' is not active in this session; call cua.getApp() first"),
                    )
                })?;
            self.enforce_consent(session_id, &handle.app_id, &handle.app_name)?;
            if req.params.get("elementId").is_some() || req.params.get("snapshotId").is_some() {
                let snapshot = req.params.get("snapshotId").and_then(Value::as_str);
                let window = req.params.get("windowId").and_then(Value::as_str);
                if snapshot.is_none()
                    || snapshot != handle.latest_snapshot_id.as_deref()
                    || window != handle.latest_window_id.as_deref()
                {
                    return Err(DshCuaError::new(
                        "STALE_SNAPSHOT",
                        if window != handle.latest_window_id.as_deref() {
                            "windowId mismatch. Include the exact windowId from the latest getState in every window operation. Only omit windowId for an app-level snapshot."
                        } else {
                            "use snapshotId and elementId together from the latest getState for this appHandle and windowId"
                        },
                    ));
                }
            }
            (Some(handle.app_id), Some(handle.app_name))
        } else {
            (None, None)
        };

        if !matches!(req.method.as_str(), "getHeldInputs" | "releaseHeldInputs") {
            self.ensure_helper_ready()?;
        }
        if let Some(caps) = self.registry.capabilities() {
            caps.check(req)?;
        } else if matches!(req.method.as_str(), "getText" | "getInputCapabilities")
            || req.params.get("rootElementId").is_some()
            || req.params.get("region").is_some()
        {
            return Err(DshCuaError::new(
                "CAPABILITIES_REQUIRED",
                "Call getCapabilities before using OCR, regions or subtrees",
            )
            .rejected());
        }
        let window_id = req
            .params
            .get("windowId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let use_system_input = req.params.get("useSystemInput").and_then(Value::as_bool);
        if _input.is_some() {
            if let Some(app) = app_id.as_deref() {
                self.sessions.check_input_owner(session_id, app)?;
            }
        }

        if let Some(obs) = &self.observer {
            obs.on_submit(CuaOperationSubmitEventDto {
                session_id: session_id.to_string(),
                method: req.method.clone(),
                app_id: app_id.clone(),
                app_name: app_name.clone(),
                window_id: window_id.clone(),
                use_system_input,
            });
            obs.on_prepare(CuaOperationPrepareEventDto {
                session_id: session_id.to_string(),
                method: req.method.clone(),
                window_id: window_id.clone(),
                input_kind: input_kind_for_method(&req.method).map(str::to_string),
            });
        }

        if req.method == "getState" {
            if let Some(handle_id) = req.params.get("appHandle").and_then(Value::as_str) {
                self.sessions.invalidate_snapshot(session_id, handle_id);
            }
        }

        // getApp requires consent but only obtains a session-local handle.
        // Launching or activating the application are separate operations.
        let write = req.method != "getApp" && crate::method_is_mutating(&req.method);
        // The session lock serializes even concurrent QuickJS calls. Catching
        // an error must not allow another write after an uncertain dispatch.
        if write
            && effects
                .pending
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return Err(DshCuaError::new(
                "CUA_OUTCOME_UNKNOWN",
                "a previous write is unconfirmed. Recheck application state before continuing",
            ));
        }
        // Arm cleanup before awaiting the provider so cancellation cannot lose
        // the first down. A later receipt must not erase earlier uncertainty.
        let armed_down = matches!(req.method.as_str(), "sendKeyEvent" | "toggleMouse")
            && req.params["direction"] == "down"
            && self.sessions.begin_input_down(session_id);
        // Track before awaiting. A dropped future is not proof of non-delivery.
        self.sessions.dispatched(session_id);
        // A diff always compares two full reads. Never rely on a provider's
        // interpretation of showDiff or treat a partial tree as a baseline.
        let baseline = if req.method == "getState" {
            self.sessions.take_baseline(session_id)
        } else {
            None
        };
        let mut full;
        let native = if req.method == "getState" && req.params["showDiff"] == true {
            full = req.clone();
            full.params["showDiff"] = json!(false);
            full.params["details"] = json!(true);
            &full
        } else {
            req
        };
        let mut output = provider
            .dispatch(session_id, native)
            .await
            .inspect_err(|err| {
                if write && err.rejected {
                    if armed_down {
                        self.sessions.resolve_input_down(session_id);
                    }
                    effects.pending.fetch_sub(1, Ordering::AcqRel);
                }
            })?;
        if write {
            // Keep the dispatch unconfirmed on a contradictory receipt. Do
            // not clear held inputs or let JS perform a second write.
            validate_write_receipt(&output)?;
        }

        // Merge policy-level `systemInput` into `getCapabilities` response.
        if req.method == "getCapabilities" {
            let caps = crate::capabilities::Capabilities::from_response(&output)?;
            self.registry
                .update_capabilities(&provider, Some(caps.clone()), None);
            if let Some(obj) = output.as_object_mut() {
                if let Some(names) = caps.methods {
                    obj.insert("methods".into(), json!(names));
                }
                let native_allows = obj
                    .get("systemInput")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                obj.insert(
                    "systemInput".into(),
                    json!(native_allows && !policy.system_input_blocked),
                );
            }
        }

        // Track handles, snapshots, and held inputs.
        match req.method.as_str() {
            "getInputCapabilities" => crate::window_input::check_window(
                &output,
                self.registry
                    .capabilities()
                    .as_ref()
                    .and_then(|c| c.methods.as_deref()),
            )?,
            "getText" => crate::ocr::validate(&req.params, &output)?,
            "getApp" => {
                // An authenticated provider may evict stale handles in this session.
                if let Some(Value::Array(retired)) = output
                    .as_object_mut()
                    .and_then(|o| o.remove("retiredAppHandles"))
                {
                    self.sessions.retire_handles(session_id, &retired);
                }
                let handle = required_native_id(&output, "appHandle")?;
                let resolved_id = required_native_id(&output, "appId")?;
                let name = output
                    .get("appName")
                    .and_then(Value::as_str)
                    .unwrap_or(resolved_id);
                if is_forbidden_app_target(resolved_id) || is_forbidden_app_target(name) {
                    return Err(DshCuaError::new(
                        "APP_TARGET_FORBIDDEN",
                        "the resolved application is forbidden for computer use",
                    ));
                }
                if Some(resolved_id) != app_id.as_deref() {
                    return Err(DshCuaError::new("APP_TARGET_MISMATCH",
                        "the resolved application does not match the exact authorized application ID"));
                }
                // Permission may have been revoked while the provider was resolving the ID.
                self.enforce_consent(session_id, resolved_id, name)?;
                self.sessions.register_handle(
                    session_id,
                    handle.into(),
                    resolved_id.into(),
                    name.into(),
                );
            }
            "getState" => {
                let snapshot = required_native_id(&output, "snapshotId")?.to_owned();
                // Older providers may omit these echoes. A null window ID
                // represents the app surface only when no window was requested.
                for field in ["appHandle", "windowId"] {
                    if output.get(field).is_some_and(|id| id != &req.params[field]) {
                        return Err(DshCuaError::new(
                            "INVALID_PROVIDER_RESPONSE",
                            format!("getState returned a conflicting {field}"),
                        ));
                    }
                }
                if let Some(handle) = req.params.get("appHandle").and_then(Value::as_str) {
                    self.sessions
                        .set_snapshot(session_id, handle, snapshot, window_id);
                    let next =
                        crate::observations::Baseline::project(baseline, &req.params, &mut output);
                    self.sessions.save_baseline(session_id, handle, next);
                }
            }
            "toggleMouse" | "sendKeyEvent" => {
                let input = CuaHeldInput::from_request(req);
                if req.params["direction"] == "down" {
                    self.sessions.record_held_input(session_id, input);
                    if armed_down {
                        self.sessions.resolve_input_down(session_id);
                    }
                } else {
                    self.sessions.release_matching_input(session_id, &input);
                }
            }
            "releaseHeldInputs" => {
                self.confirm_release(session_id, &output)?;
                self.sessions.clear_held_inputs(session_id);
            }
            _ => {}
        }

        if matches!(req.method.as_str(), "getApp" | "listWindows") {
            self.sessions.observe_target(session_id, req, &output);
            if let Some(app) = output.as_object_mut() {
                app.remove("processStart");
            }
            if let Some(rows) = output.as_array_mut() {
                for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                    row.remove("observedNumber");
                }
            }
        }
        if matches!(
            req.method.as_str(),
            "getState" | "getText" | "screenshot" | "getInputCapabilities"
        ) {
            let id = &req.params["appHandle"];
            if self
                .sessions
                .lookup_handle(session_id, id.as_str().unwrap_or_default())
                .is_none()
            {
                return Err(DshCuaError::new(
                    "INVALID_APP_HANDLE",
                    "access revoked during observation",
                ));
            }
            if let Some(app) = app_id.as_deref() {
                self.enforce_consent(session_id, app, app)?;
            }
        }
        if write {
            if input_kind_for_method(&req.method).is_some() {
                self.sessions.publish_input(session_id, req, &output);
            }
            effects.wrote.store(true, Ordering::Release);
            effects.pending.fetch_sub(1, Ordering::AcqRel);
        }
        Ok(output)
    }

    /// Reset session handles and release any held inputs while preserving durable app grants.
    pub async fn reset_session(&self, session_id: &str) -> Result<Value, DshCuaError> {
        let _operation = self.sessions.begin_operation(session_id).await;
        self.sessions.invalidate_handles(session_id);
        self.permissions.clear_session(session_id);
        let (_, provider) = self.require_provider()?;
        let release = provider.reset_session(session_id).await?;
        validate_write_receipt(&release)?;
        let released = self.confirm_release(session_id, &release)?;
        self.sessions.reset_session(session_id);
        Ok(json!({
            "reset": true,
            "session_id": session_id,
            "released_held_inputs": released,
        }))
    }

    fn confirm_release(&self, session_id: &str, release: &Value) -> Result<u64, DshCuaError> {
        let released = release
            .get("released")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                DshCuaError::new(
                    "INVALID_PROVIDER_RESPONSE",
                    "missing native released input count",
                )
            })?;
        if released < self.sessions.held_inputs(session_id).len() as u64
            || (release["binding_missing"] == true && self.sessions.needs_input_cleanup(session_id))
        {
            return Err(DshCuaError::new(
                "INPUT_RELEASE_UNCONFIRMED",
                "native provider did not confirm release of all held inputs",
            ));
        }
        Ok(released)
    }

    pub(crate) fn require_provider(&self) -> Result<(String, Arc<dyn CuaProvider>), DshCuaError> {
        self.registry.current().ok_or_else(|| {
            DshCuaError::new(
                "PROVIDER_UNAVAILABLE",
                "no computer-use provider is currently registered",
            )
        })
    }

    fn enforce_consent(
        &self,
        session_id: &str,
        app_id: &str,
        app_name: &str,
    ) -> Result<(), DshCuaError> {
        match self
            .permissions
            .check_access(session_id, app_id, &BTreeMap::new())
        {
            CuaAccessOutcome::Allowed => Ok(()),
            CuaAccessOutcome::Denied => Err(DshCuaError::new(
                "APP_ACCESS_DENIED",
                format!("access to application '{app_name}' ({app_id}) was denied"),
            )),
            CuaAccessOutcome::NeedsConsent => {
                if self.unattended_consent {
                    let desc = CuaAppDescriptor {
                        id: app_id.to_string(),
                        app_name: app_name.to_string(),
                        executable_path: None,
                        icon_target: None,
                        attributes: BTreeMap::new(),
                    };
                    self.permissions
                        .record_decision(session_id, &desc, CuaConsentChoice::SessionOnly)
                        .map_err(|e| DshCuaError::new("PERMISSION_STORE_ERROR", e))?;
                    Ok(())
                } else {
                    Err(DshCuaError::new(
                        "APP_CONSENT_REQUIRED",
                        format!(
                            "application '{app_name}' ({app_id}) requires user consent before computer use. Ask an administrator to approve this exact application ID in Computer Use settings."
                        ),
                    ))
                }
            }
        }
    }
}

/// Providers can return method-specific JSON. Where a dispatch flag is
/// present, only a boolean true confirms it. A negative result is not a
/// guarantee that the native action had no effect.
fn validate_write_receipt(output: &Value) -> Result<(), DshCuaError> {
    if matches!(output, Value::Null | Value::Bool(false))
        || output
            .get("dispatched")
            .is_some_and(|flag| flag.as_bool() != Some(true))
    {
        return Err(DshCuaError::new(
            "INVALID_PROVIDER_RESPONSE",
            "native write was not confirmed. Recheck application state before continuing",
        ));
    }
    Ok(())
}

fn required_native_id<'a>(output: &'a Value, field: &str) -> Result<&'a str, DshCuaError> {
    output
        .get(field)
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| {
            DshCuaError::new(
                "INVALID_PROVIDER_RESPONSE",
                format!("missing or invalid native {field}"),
            )
        })
}

fn input_kind_for_method(method: &str) -> Option<&'static str> {
    match method {
        "mouseMove" | "toggleMouse" | "click" | "drag" | "scroll" | "setValue"
        | "performAction" | "invoke" => Some("pointer"),
        "pressKey" | "sendKeyEvent" => Some("key"),
        "typeText" | "paste" => Some("text"),
        _ => None,
    }
}

#[cfg(test)]
#[path = "dsh_engine_tests.rs"]
mod tests;
