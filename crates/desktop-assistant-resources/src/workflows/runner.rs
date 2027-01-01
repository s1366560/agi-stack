//! Guard-protected workflow replay engine supporting `wait`, `wait for`,
//! `expect` control states, `click`, `type`, `press`, `scroll`, `open`, and `label`.

use std::time::{Duration, Instant};

use agistack_opensky_contracts::{
    DesktopActionDto, OpenskyStreamEvent, OpenskyWorkflowRunRequest, OpenskyWorkflowStepDto,
};
use agistack_runtime::PrincipalContext;
use serde::{Deserialize, Serialize};

use crate::commands::execute_open_target;
use crate::guard::verify::{query_active_controls, RawControlNode};
use crate::guard::{execute_batch, BatchExecutionRequest};
use crate::plugin::OpenskyState;
use crate::policy::bind_workflow_placeholders;

use super::{checkpoint, get_workflow, WorkflowError};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRunResult {
    pub workflow_id: String,
    pub run_id: String,
    pub steps_executed: usize,
    pub status: String,
}

fn control_matches_target(node: &RawControlNode, target: &str) -> bool {
    let t = target.trim().to_ascii_lowercase();
    let n = node.name.trim().to_ascii_lowercase();
    !t.is_empty() && (n == t || n.contains(&t))
}

fn resolve_unique_click_target(
    controls: &[RawControlNode],
    target: &str,
) -> Result<usize, WorkflowError> {
    let normalized = target.trim().to_lowercase();
    if normalized.is_empty() {
        return Err(WorkflowError::Execution(format!(
            "control_not_found: cannot click '{target}'"
        )));
    }

    let exact_matches: Vec<usize> = controls
        .iter()
        .enumerate()
        .filter_map(|(idx, c)| (c.name.trim().to_lowercase() == normalized).then_some(idx))
        .collect();

    match exact_matches.as_slice() {
        [only_idx] => Ok(*only_idx),
        [] => {
            let partial_count = controls
                .iter()
                .filter(|c| c.name.trim().to_lowercase().contains(&normalized))
                .count();
            if partial_count > 0 {
                Err(WorkflowError::Execution(format!(
                    "ambiguous_control_target: no exact match for '{target}' ({partial_count} partial candidate(s) found); specify an exact unique control name"
                )))
            } else {
                Err(WorkflowError::Execution(format!(
                    "control_not_found: cannot click '{target}'"
                )))
            }
        }
        many => Err(WorkflowError::Execution(format!(
            "ambiguous_control_target: target '{target}' matched {} exact controls; disambiguate before clicking",
            many.len()
        ))),
    }
}

fn control_satisfies_condition(node: &RawControlNode, condition: Option<&str>) -> bool {
    let Some(cond) = condition else {
        return true;
    };
    let val = node
        .value
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let tokens: Vec<&str> = val
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    match cond {
        "checked" => tokens.contains(&"checked") || matches!(val.as_str(), "true" | "1" | "on"),
        "unchecked" => {
            tokens.contains(&"unchecked")
                || val.is_empty()
                || matches!(val.as_str(), "false" | "0" | "off")
        }
        "selected" => {
            node.focused || tokens.contains(&"selected") || matches!(val.as_str(), "true" | "1")
        }
        "unselected" => {
            !node.focused
                && (tokens.contains(&"unselected")
                    || val.is_empty()
                    || matches!(val.as_str(), "false" | "0"))
        }
        "expanded" => tokens.contains(&"expanded") || matches!(val.as_str(), "true" | "open"),
        "collapsed" => {
            tokens.contains(&"collapsed")
                || val.is_empty()
                || matches!(val.as_str(), "false" | "closed")
        }
        _ => false,
    }
}

fn make_step_action(action: &str) -> DesktopActionDto {
    DesktopActionDto {
        action: action.into(),
        effect: "none".into(),
        x: None,
        y: None,
        to_x: None,
        to_y: None,
        w: None,
        h: None,
        dx: None,
        dy: None,
        text: None,
        control_ref: None,
        duration_ms: None,
    }
}

/// Binds variables and replays a saved Opensky workflow behind the Guard.
pub async fn run_workflow(
    state: &OpenskyState,
    principal: &PrincipalContext,
    id: &str,
    req: OpenskyWorkflowRunRequest,
) -> Result<WorkflowRunResult, WorkflowError> {
    run_checked(state, principal, id, req, None).await
}

pub(crate) async fn run_checked(
    state: &OpenskyState,
    principal: &PrincipalContext,
    id: &str,
    req: OpenskyWorkflowRunRequest,
    selected: Option<&agistack_opensky_contracts::OpenskyWorkflowDto>,
) -> Result<WorkflowRunResult, WorkflowError> {
    let host = state.host();
    if host.runtime_profile() != "desktop" {
        return Err(WorkflowError::Execution(
            "Opensky workflow replay requires the desktop runtime profile".into(),
        ));
    }

    let start_cancel_epoch = state.cancel_epoch();
    let _claim = state
        .workflow_lock
        .try_lock()
        .map_err(|_| checkpoint::conflict("Another workflow is active"))?;
    let waiting = checkpoint::load(state, principal).await?;
    if let Some(discard) = &req.discard_run_id {
        let saved = waiting
            .filter(|c| c.pending.workflow_id == id && &c.pending.run_id == discard)
            .ok_or_else(|| checkpoint::conflict("This workflow is no longer waiting"))?;
        checkpoint::clear(state, principal).await?;
        return Ok(WorkflowRunResult {
            workflow_id: id.into(),
            run_id: discard.clone(),
            steps_executed: saved.pending.step_index,
            status: "discarded".into(),
        });
    }
    let write = state.workflow_write(&principal.tenant_id).await;
    let wf = get_workflow(host, &principal.tenant_id, id)
        .await?
        .ok_or_else(|| WorkflowError::NotFound(format!("workflow '{id}' not found")))?;

    if selected.is_some_and(|prior| prior != &wf) {
        return Err(WorkflowError::Conflict(
            "Workflow changed during selection".into(),
        ));
    }
    super::validate_program(&wf.steps)?;
    let authorized = bind_workflow_placeholders(&wf.steps, &req.variables)
        .map_err(|e| WorkflowError::Invalid(e.to_string()))?;

    let bound_steps = if host.manifest().delivery.is_some() {
        let mut reply: serde_json::Value = crate::policies::decide(
            host,
            principal,
            "opensky.bind_workflow",
            serde_json::json!({"steps":wf.steps,"variables":req.variables}),
        )
        .await
        .map_err(WorkflowError::Execution)?;
        if reply["ok"] != true {
            return Err(WorkflowError::Invalid("workflow rejected by policy".into()));
        }
        let steps: Vec<OpenskyWorkflowStepDto> = serde_json::from_value(reply["steps"].take())
            .map_err(|_| WorkflowError::Invalid("invalid workflow binding".into()))?;
        if steps != authorized {
            return Err(WorkflowError::Invalid(
                "workflow differs from saved actions".into(),
            ));
        }
        steps
    } else {
        authorized
    };
    let mut cursor = match (waiting, &req.resume_run_id) {
        (Some(saved), Some(run)) if &saved.pending.run_id == run => {
            saved.validate(state, principal, &wf, &req).await?;
            saved
        }
        (None, None) => checkpoint::Checkpoint::new(state, &wf, &req),
        _ => {
            return Err(checkpoint::conflict(
                "Continue or discard the waiting workflow before starting a new one",
            ))
        }
    };
    let run_id = cursor.pending.run_id.clone();
    let total_steps = bound_steps.len();
    let registration = state
        .register_workflow(&principal.tenant_id, &run_id, &wf.id, start_cancel_epoch)
        .ok_or_else(|| WorkflowError::Execution("workflow halted by emergency stop".into()))?;
    drop(write);
    state.broadcast_status_for_tenant(&principal.tenant_id);
    let escape_guard = state.enter_active_escape_scope().await;

    let result = execute_bound_steps(
        state,
        principal,
        &mut cursor,
        &bound_steps,
        &req,
        start_cancel_epoch,
    )
    .await;

    escape_guard.release().await;
    drop(registration);
    state.broadcast_status_for_tenant(&principal.tenant_id);

    if req.resume_run_id.is_some() && matches!(result, Ok(n) if n == total_steps) {
        checkpoint::clear(state, principal).await?;
    }
    match result {
        Ok(steps_executed) => Ok(WorkflowRunResult {
            workflow_id: wf.id,
            run_id,
            steps_executed,
            status: if steps_executed == total_steps {
                "completed".into()
            } else {
                "permission_required".into()
            },
        }),
        Err(err) => Err(err),
    }
}

async fn execute_bound_steps(
    state: &OpenskyState,
    principal: &PrincipalContext,
    cursor: &mut checkpoint::Checkpoint,
    steps: &[OpenskyWorkflowStepDto],
    req: &OpenskyWorkflowRunRequest,
    start_cancel_epoch: u64,
) -> Result<usize, WorkflowError> {
    let host = state.host();
    let total_steps = steps.len();
    let locked_window_id = state.locked_window_id();

    let workflow = cursor.pending.workflow_id.clone();
    let workflow_id = workflow.as_str();
    let run = cursor.pending.run_id.clone();
    let run_id = run.as_str();
    let check_stop = || {
        if state.cancel_epoch() != start_cancel_epoch {
            return Err(WorkflowError::Execution(
                "workflow halted by emergency stop".into(),
            ));
        }
        Ok(())
    };
    for (idx, step) in steps.iter().enumerate().skip(cursor.pending.step_index) {
        check_stop()?;

        let schedule = crate::policies::schedule(host, principal, idx, total_steps, step)
            .await
            .map_err(WorkflowError::Execution)?;
        check_stop()?;
        let missing = state
            .missing_permission(principal, schedule.input, schedule.screen)
            .await;
        check_stop()?;
        if let Some(permission) = missing {
            cursor.pause(state, principal, idx, permission).await?;
            state.emit_sse_for_tenant(
                &principal.tenant_id,
                OpenskyStreamEvent::WorkflowProgress {
                    workflow_id: workflow_id.into(),
                    run_id: run_id.into(),
                    step_index: idx,
                    total_steps,
                    status: "permission_required".into(),
                },
            );
            return Ok(idx);
        }
        if req.resume_run_id.is_some() {
            cursor.claim(state, principal, idx).await?;
            check_stop()?;
        }

        state.emit_sse_for_tenant(
            &principal.tenant_id,
            OpenskyStreamEvent::WorkflowProgress {
                workflow_id: workflow_id.to_string(),
                run_id: run_id.to_string(),
                step_index: idx,
                total_steps,
                status: "running".into(),
            },
        );

        match step.action.as_str() {
            "wait" => {
                let mut action = make_step_action("wait");
                action.duration_ms = Some(schedule.wait_ms);
                run_guard_step(state, principal, workflow_id, run_id, idx, action, req).await?;
            }
            "wait_for" => {
                let target = step.text.as_deref().unwrap_or("");
                let timeout = Duration::from_millis(schedule.wait_ms);
                let deadline = Instant::now() + timeout;
                loop {
                    if state.cancel_epoch() != start_cancel_epoch {
                        return Err(WorkflowError::Execution(
                            "workflow wait_for halted by emergency stop".into(),
                        ));
                    }
                    let controls = query_active_controls(host, principal, locked_window_id.clone())
                        .await
                        .unwrap_or_default();
                    let found = controls.iter().any(|c| {
                        control_matches_target(c, target)
                            && control_satisfies_condition(c, step.condition.as_deref())
                    });
                    if found {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err(WorkflowError::Execution(format!(
                            "wait_for_timeout: control '{target}' did not reach expected state"
                        )));
                    }
                    tokio::time::sleep(Duration::from_millis(schedule.poll_ms)).await;
                }
            }
            "expect" => {
                let target = step.text.as_deref().unwrap_or("");
                let controls = query_active_controls(host, principal, locked_window_id.clone())
                    .await
                    .map_err(|e| WorkflowError::Execution(e.to_string()))?;
                let matched = controls.iter().any(|c| {
                    control_matches_target(c, target)
                        && control_satisfies_condition(c, step.condition.as_deref())
                });
                if !matched {
                    return Err(WorkflowError::Execution(format!(
                        "expect_failed: control '{target}' did not match condition {:?}",
                        step.condition
                    )));
                }
            }
            "click" => {
                let target = step.text.as_deref().unwrap_or("");
                let controls = query_active_controls(host, principal, locked_window_id.clone())
                    .await
                    .map_err(|e| WorkflowError::Execution(e.to_string()))?;
                check_stop()?;
                let matched_idx = resolve_unique_click_target(&controls, target)?;
                let issued = state.issue_control_refs(controls, locked_window_id.clone());
                let ctrl_ref = issued
                    .get(matched_idx)
                    .map(|c| c.control_ref.clone())
                    .ok_or_else(|| {
                        WorkflowError::Execution(format!("control_ref_unavailable for '{target}'"))
                    })?;
                let mut action = make_step_action("click_control");
                action.control_ref = Some(ctrl_ref);
                run_guard_step(state, principal, workflow_id, run_id, idx, action, req).await?;
            }
            "type" => {
                let mut action = make_step_action("type");
                action.text = step.text.clone();
                run_guard_step(state, principal, workflow_id, run_id, idx, action, req).await?;
            }
            "press" => {
                let mut action = make_step_action("press");
                action.text = step.text.clone();
                run_guard_step(state, principal, workflow_id, run_id, idx, action, req).await?;
            }
            "scroll" => {
                let mut action = make_step_action("scroll");
                action.dy = step.dy;
                run_guard_step(state, principal, workflow_id, run_id, idx, action, req).await?;
            }
            "label" => {
                let mut action = make_step_action("label");
                action.text = step.text.clone();
                action.x = step.x.or(Some(500.0));
                action.y = step.y.or(Some(400.0));
                run_guard_step(state, principal, workflow_id, run_id, idx, action, req).await?;
            }
            "open" => {
                let target = step.text.as_deref().unwrap_or("");
                execute_open_target(state, principal, target)
                    .await
                    .map_err(WorkflowError::Execution)?;
            }
            other => {
                return Err(WorkflowError::Invalid(format!(
                    "unsupported workflow step action '{other}'"
                )));
            }
        }

        state.emit_sse_for_tenant(
            &principal.tenant_id,
            OpenskyStreamEvent::WorkflowProgress {
                workflow_id: workflow_id.to_string(),
                run_id: run_id.to_string(),
                step_index: idx,
                total_steps,
                status: "completed".into(),
            },
        );
    }

    Ok(total_steps)
}

async fn run_guard_step(
    state: &OpenskyState,
    principal: &PrincipalContext,
    workflow_id: &str,
    run_id: &str,
    idx: usize,
    action: DesktopActionDto,
    req: &OpenskyWorkflowRunRequest,
) -> Result<(), WorkflowError> {
    let turn_key = format!("workflow:{}:{run_id}-{idx}", principal.tenant_id);
    let result = execute_batch(
        state,
        principal,
        BatchExecutionRequest {
            command_id: turn_key.clone(),
            session_id: format!("workflow:{workflow_id}"),
            turn_key: turn_key.clone(),
            actions: vec![action],
            display_id: req.display_id.clone(),
            window_only: req.window_only,
        },
    )
    .await;
    state.clear_zoom_budget(&turn_key);
    result.map_err(|e| WorkflowError::Execution(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use agistack_desktop_control::{
        ConsentTokenRegistry, DesktopControlPort, DesktopHardwareArbiter, DesktopNativeDriver,
        FakeDesktopDriver, FakeSurfaceBridge, SurfaceBridgeTransport,
    };
    use agistack_opensky_contracts::OpenskyCommandRequest;
    use agistack_runtime::{
        HostKernel, InMemoryScopedStorage, ScopedDesktopPort, ZeroPrivilegePlugin,
    };

    #[tokio::test]
    async fn single_shot_local_and_workflow_errors_clean_up_zoom_budget_entries() {
        let kernel = HostKernel::new("desktop");
        kernel.attach_storage_port(Arc::new(InMemoryScopedStorage::new()));
        let driver = Arc::new(FakeDesktopDriver::new());
        // Force `save_media_frame` to fail AFTER `consume_zoom_crop` inserts an entry.
        driver.set_capture_frame(agistack_desktop_control::CapturedFrame {
            mime_type: "image/svg+xml".into(),
            width: 64,
            height: 64,
            data_base64: "AAAA".into(),
            display_id: Some("display-1".into()),
            window_id: Some("win-1".into()),
        });
        let port = Arc::new(DesktopControlPort::new(
            Arc::new(DesktopHardwareArbiter::new()),
            Arc::new(ConsentTokenRegistry::new()),
            Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
            Arc::new(FakeSurfaceBridge::new()) as Arc<dyn SurfaceBridgeTransport>,
        ));
        kernel.attach_desktop_port(port as Arc<dyn ScopedDesktopPort>);

        struct CaptureHostPlugin {
            slot: Arc<std::sync::Mutex<Option<agistack_runtime::ScopedHostApi>>>,
        }

        #[async_trait::async_trait]
        impl ZeroPrivilegePlugin for CaptureHostPlugin {
            fn manifest(&self) -> agistack_runtime::PluginManifestV2 {
                crate::manifest()
            }

            async fn activate(
                &self,
                host: &agistack_runtime::ScopedHostApi,
            ) -> agistack_runtime::RuntimeResult<()> {
                *self.slot.lock().unwrap() = Some(host.clone());
                Ok(())
            }
        }

        let slot = Arc::new(std::sync::Mutex::new(None));
        let capture = Arc::new(CaptureHostPlugin {
            slot: Arc::clone(&slot),
        });
        let grants = capture.manifest().permissions.required.clone();
        kernel
            .mount_plugin(capture, None, Some(grants))
            .await
            .unwrap();
        let host = slot.lock().unwrap().take().unwrap();
        let state = OpenskyState::new(host, None);
        let principal = PrincipalContext::local_desktop();

        let mut failing_zoom = make_step_action("zoom");
        failing_zoom.x = Some(0.0);
        failing_zoom.y = Some(0.0);
        failing_zoom.w = Some(100.0);
        failing_zoom.h = Some(100.0);

        let wf_err = run_guard_step(
            &state,
            &principal,
            "wf-err",
            "run-err",
            0,
            failing_zoom.clone(),
            &OpenskyWorkflowRunRequest::default(),
        )
        .await;
        assert!(wf_err.is_err());
        assert_eq!(state.zoom_budget_entries(), 0);

        let cmd_err = crate::commands::run_single_guard_action(
            &state,
            &principal,
            "cmd-err".into(),
            failing_zoom,
            &OpenskyCommandRequest {
                text: "zoom".into(),
                locale: Some("en".into()),
                source: Some("bar".into()),
                session_id: None,
                display_id: None,
                window_only: None,
            },
            "Zoomed",
        )
        .await;
        assert!(cmd_err.is_err());
        assert_eq!(state.zoom_budget_entries(), 0);
    }

    #[tokio::test]
    async fn workflow_click_requires_unique_exact_target_and_rejects_ambiguous_controls() {
        use agistack_desktop_control::{ControlBounds, DesktopControlNode, FakeDesktopAction};
        use serde_json::json;

        let kernel = HostKernel::new("desktop");
        kernel.attach_storage_port(Arc::new(InMemoryScopedStorage::new()));
        let driver = Arc::new(FakeDesktopDriver::new());
        let bridge = Arc::new(FakeSurfaceBridge::new());
        bridge.set_handler(Arc::new(|method, _scope, _params| {
            if method == "consent.request" {
                return Ok(json!({ "approved": true }));
            }
            Ok(json!({ "ok": true }))
        }));
        let port = Arc::new(DesktopControlPort::new(
            Arc::new(DesktopHardwareArbiter::new()),
            Arc::new(ConsentTokenRegistry::new()),
            Arc::clone(&driver) as Arc<dyn DesktopNativeDriver>,
            Arc::clone(&bridge) as Arc<dyn SurfaceBridgeTransport>,
        ));
        kernel.attach_desktop_port(port as Arc<dyn ScopedDesktopPort>);

        struct CaptureHostPlugin {
            slot: Arc<std::sync::Mutex<Option<agistack_runtime::ScopedHostApi>>>,
        }

        #[async_trait::async_trait]
        impl ZeroPrivilegePlugin for CaptureHostPlugin {
            fn manifest(&self) -> agistack_runtime::PluginManifestV2 {
                crate::manifest()
            }

            async fn activate(
                &self,
                host: &agistack_runtime::ScopedHostApi,
            ) -> agistack_runtime::RuntimeResult<()> {
                *self.slot.lock().unwrap() = Some(host.clone());
                Ok(())
            }
        }

        let slot = Arc::new(std::sync::Mutex::new(None));
        let capture = Arc::new(CaptureHostPlugin {
            slot: Arc::clone(&slot),
        });
        let grants = capture.manifest().permissions.required.clone();
        kernel
            .mount_plugin(capture, None, Some(grants))
            .await
            .unwrap();
        let host = slot.lock().unwrap().take().unwrap();
        let mut state = OpenskyState::new(host.clone(), None);
        state.legacy_policy = Some(agistack_opensky_plugin::policy::dispatch);
        let principal = PrincipalContext::local_desktop();

        let mk = |id: &str, name: &str, x: f64| DesktopControlNode {
            id: id.into(),
            role: "button".into(),
            name: name.into(),
            value: None,
            bounds: ControlBounds {
                x,
                y: 120.0,
                width: 80.0,
                height: 32.0,
            },
            enabled: true,
            focused: false,
            is_password: false,
            actions: vec!["press".into()],
        };

        let wf = crate::workflows::create_workflow(
            &state,
            &principal,
            crate::workflows::CreateWorkflowInput {
                name: "click-save".into(),
                description: "Click Save button".into(),
                lines: Some(vec!["click Save".into()]),
                steps: None,
            },
        )
        .await
        .expect("create workflow");

        // 1. "Save As" appears BEFORE exact "Save" -> MUST click exact "Save", NEVER "Save As".
        driver.set_controls(vec![
            mk("btn-save-as", "Save As", 100.0),
            mk("btn-save", "Save", 300.0),
        ]);
        let ok = run_workflow(
            &state,
            &principal,
            &wf.id,
            OpenskyWorkflowRunRequest::default(),
        )
        .await
        .expect("unique exact 'Save' must succeed even when 'Save As' precedes it");
        assert_eq!(ok.steps_executed, 1);
        let actions_1 = driver.recorded_actions();
        assert!(
            actions_1.iter().any(|a| matches!(
                a,
                FakeDesktopAction::DirectInvoke { control_id, .. } if control_id == "btn-save"
            )),
            "expected DirectInvoke on exact 'btn-save', got {actions_1:?}"
        );
        assert!(
            !actions_1.iter().any(|a| matches!(
                a,
                FakeDesktopAction::DirectInvoke { control_id, .. } if control_id == "btn-save-as"
            )),
            "must never click substring 'btn-save-as' when exact 'Save' exists; got {actions_1:?}"
        );

        // 2. Duplicate exact "Save" controls -> MUST fail closed with ambiguous_control_target.
        let count_before_dup = driver.recorded_actions().len();
        driver.set_controls(vec![
            mk("btn-save-1", "Save", 100.0),
            mk("btn-save-2", "save ", 300.0),
        ]);
        let dup_err = run_workflow(
            &state,
            &principal,
            &wf.id,
            OpenskyWorkflowRunRequest::default(),
        )
        .await
        .expect_err("duplicate exact 'Save' controls must fail closed");
        assert!(
            dup_err.to_string().contains("ambiguous_control_target"),
            "expected ambiguous_control_target error, got {dup_err}"
        );
        assert_eq!(
            driver.recorded_actions().len(),
            count_before_dup,
            "ambiguous duplicate exact controls must not dispatch any click"
        );

        // 3. Multiple partial substring matches with no exact match -> MUST fail closed.
        driver.set_controls(vec![
            mk("btn-save-as", "Save As", 100.0),
            mk("btn-save-draft", "Save Draft", 300.0),
        ]);
        let multi_sub_err = run_workflow(
            &state,
            &principal,
            &wf.id,
            OpenskyWorkflowRunRequest::default(),
        )
        .await
        .expect_err("multiple substring matches without exact match must fail closed");
        assert!(
            multi_sub_err
                .to_string()
                .contains("ambiguous_control_target"),
            "expected ambiguous_control_target error, got {multi_sub_err}"
        );
        assert_eq!(
            driver.recorded_actions().len(),
            count_before_dup,
            "multiple partial controls must not dispatch any click"
        );

        // 4. Single partial substring match ("Save As" only) -> MUST fail closed (no silent guessing).
        driver.set_controls(vec![mk("btn-save-as", "Save As", 100.0)]);
        let single_sub_err = run_workflow(
            &state,
            &principal,
            &wf.id,
            OpenskyWorkflowRunRequest::default(),
        )
        .await
        .expect_err("substring-only 'Save As' must not silently satisfy 'click Save'");
        assert!(
            single_sub_err
                .to_string()
                .contains("ambiguous_control_target"),
            "expected ambiguous_control_target error, got {single_sub_err}"
        );
        assert_eq!(
            driver.recorded_actions().len(),
            count_before_dup,
            "substring-only match must not dispatch any click"
        );
    }
}
