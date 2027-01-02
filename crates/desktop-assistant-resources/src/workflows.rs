//! Tenant-scoped workflow persistence and execution authority.
//! The admitted package compiles and orders edits and resolves user references.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use agistack_opensky_contracts::{OpenskyWorkflowDto, OpenskyWorkflowStepDto};
use agistack_runtime::{PrincipalContext, ScopedHostApi};
use serde::Deserialize;
use serde_json::{json, Value};

pub(crate) mod checkpoint;
mod runner;
pub(crate) use runner::run_checked;
pub use runner::run_workflow;

use crate::plugin::OpenskyState;
use crate::policies::session;
use agistack_opensky_contracts::resource::{WorkflowDraft, WorkflowRef, WorkflowSelection};

const WORKFLOW_KEY_PREFIX: &str = "opensky:workflow:";
const MAX_WORKFLOW_STEPS: usize = 64;

#[derive(Debug, Clone)]
pub enum WorkflowError {
    Invalid(String),
    Conflict(String),
    NotFound(String),
    Execution(String),
    Storage(String),
}

impl fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(m)
            | Self::Conflict(m)
            | Self::NotFound(m)
            | Self::Execution(m)
            | Self::Storage(m) => f.write_str(m),
        }
    }
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct CreateWorkflowInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub lines: Option<Vec<String>>,
    #[serde(default)]
    pub steps: Option<Vec<OpenskyWorkflowStepDto>>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct UpdateWorkflowInput {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub lines: Option<Vec<String>>,
    #[serde(default)]
    pub steps: Option<Vec<OpenskyWorkflowStepDto>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn workflow_key(id: &str) -> String {
    format!("{WORKFLOW_KEY_PREFIX}{id}")
}

fn sanitize_workflow_id(raw: &str) -> Result<String, WorkflowError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(WorkflowError::Invalid(
            "workflow id must be 1..=64 ASCII alphanumeric, '-', or '_' characters".into(),
        ));
    }
    Ok(trimmed.to_string())
}

// Enforce the driver's closed action vocabulary and hard resource bounds
// independently of the guest DSL, on new writes and before replay of old data.
fn validate_program(steps: &[OpenskyWorkflowStepDto]) -> Result<(), WorkflowError> {
    use crate::policy::commands::{is_allowlisted_open_target, is_valid_chord, MAX_SCROLL_DELTA};
    use crate::policy::workflows::MAX_LINE_CHARS;
    let invalid = || WorkflowError::Invalid("workflow exceeds desktop execution bounds".into());
    if !(1..=MAX_WORKFLOW_STEPS).contains(&steps.len()) {
        return Err(invalid());
    }
    for step in steps {
        let text = step.text.as_deref().unwrap_or_default();
        if step.duration_ms.is_some_and(|ms| ms > 15_000)
            || step.raw_line.chars().count() > MAX_LINE_CHARS
            || text.chars().count() > MAX_LINE_CHARS
            || [step.x, step.y]
                .into_iter()
                .flatten()
                .any(|n| !(0.0..=1000.0).contains(&n))
            || !match step.action.as_str() {
                "open" => is_allowlisted_open_target(text),
                "press" => is_valid_chord(text),
                "scroll" => step
                    .dy
                    .is_some_and(|n| n != 0 && (-MAX_SCROLL_DELTA..=MAX_SCROLL_DELTA).contains(&n)),
                "click" | "expect" | "wait_for" | "type" | "label" => !text.trim().is_empty(),
                "wait" => true,
                _ => false,
            }
        {
            return Err(invalid());
        }
    }
    Ok(())
}

async fn edit(
    state: &OpenskyState,
    principal: &PrincipalContext,
    input: Value,
) -> Result<WorkflowDraft, WorkflowError> {
    let result: Result<WorkflowDraft, String> =
        session(state, principal, "opensky.workflow_edit", input)
            .await
            .map_err(WorkflowError::Execution)?;
    let draft = result.map_err(WorkflowError::Invalid)?;
    if let Some(program) = &draft.program {
        validate_program(&program.steps)?;
    }
    Ok(draft)
}

fn references(workflows: &[OpenskyWorkflowDto]) -> Vec<WorkflowRef> {
    workflows
        .iter()
        .map(|w| WorkflowRef {
            id: w.id.clone(),
            name: w.name.clone(),
        })
        .collect()
}

pub async fn list_workflows(
    state: &OpenskyState,
    principal: &PrincipalContext,
) -> Result<Vec<OpenskyWorkflowDto>, WorkflowError> {
    let workflows = load_workflows(state.host(), &principal.tenant_id).await?;
    let order: Vec<usize> = session(
        state,
        principal,
        "opensky.workflow_order",
        json!({"items":references(&workflows)}),
    )
    .await
    .map_err(WorkflowError::Execution)?;
    let invalid = || WorkflowError::Execution("invalid workflow ordering".into());
    if order.len() != workflows.len() {
        return Err(invalid());
    }
    let mut slots: Vec<_> = workflows.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|i| slots.get_mut(i).and_then(Option::take).ok_or_else(invalid))
        .collect()
}

async fn load_workflows(
    host: &ScopedHostApi,
    tenant_id: &str,
) -> Result<Vec<OpenskyWorkflowDto>, WorkflowError> {
    let keys = host
        .storage_list(tenant_id, WORKFLOW_KEY_PREFIX)
        .await
        .map_err(|e| WorkflowError::Storage(e.to_string()))?;
    let mut workflows = Vec::new();
    for key in keys {
        let Some(val) = host
            .storage_get(tenant_id, &key)
            .await
            .map_err(|e| WorkflowError::Storage(e.to_string()))?
        else {
            continue;
        };
        let Ok(wf) = serde_json::from_value::<OpenskyWorkflowDto>(val) else {
            continue;
        };
        if workflow_key(&wf.id) == key {
            workflows.push(wf);
        }
    }

    Ok(workflows)
}

pub async fn get_workflow(
    host: &ScopedHostApi,
    tenant_id: &str,
    id: &str,
) -> Result<Option<OpenskyWorkflowDto>, WorkflowError> {
    let clean_id = sanitize_workflow_id(id)?;
    let val = host
        .storage_get(tenant_id, &workflow_key(&clean_id))
        .await
        .map_err(|e| WorkflowError::Storage(e.to_string()))?;
    match val {
        Some(v) => {
            let wf: OpenskyWorkflowDto = serde_json::from_value(v)
                .map_err(|e| WorkflowError::Storage(format!("corrupt workflow entry: {e}")))?;
            if wf.id != clean_id {
                return Err(WorkflowError::Storage(
                    "workflow key does not match record".into(),
                ));
            }
            Ok(Some(wf))
        }
        None => Ok(None),
    }
}

pub async fn create_workflow(
    state: &OpenskyState,
    principal: &PrincipalContext,
    input: CreateWorkflowInput,
) -> Result<OpenskyWorkflowDto, WorkflowError> {
    let host = state.host();
    let tenant_id = &principal.tenant_id;
    let mut request = json!(input);
    request["nonce"] = json!(uuid::Uuid::new_v4().simple().to_string());
    let draft = edit(state, principal, request).await?;
    let invalid = || WorkflowError::Execution("incomplete workflow decision".into());
    let program = draft.program.ok_or_else(invalid)?;
    let name = draft.name.ok_or_else(invalid)?;
    let description = draft.description.ok_or_else(invalid)?;
    let keys = draft.keys.ok_or_else(invalid)?;
    let mut selected = None;
    for candidate in keys {
        let id = sanitize_workflow_id(&candidate)?;
        if host
            .storage_get(tenant_id, &workflow_key(&id))
            .await
            .map_err(|e| WorkflowError::Storage(e.to_string()))?
            .is_none()
        {
            selected = Some(id);
            break;
        }
    }
    let id =
        selected.ok_or_else(|| WorkflowError::Conflict("workflow id already in use".into()))?;
    let ts = now_ms();
    let dto = OpenskyWorkflowDto {
        id: id.clone(),
        name,
        description,
        version: 1,
        steps: program.steps,
        variables: program.variables,
        created_at_ms: ts,
        updated_at_ms: ts,
    };
    let value = serde_json::to_value(&dto).map_err(|e| WorkflowError::Storage(e.to_string()))?;
    host.storage_set(tenant_id, &workflow_key(&id), value)
        .await
        .map_err(|e| WorkflowError::Storage(e.to_string()))?;
    Ok(dto)
}

pub async fn update_workflow(
    state: &OpenskyState,
    principal: &PrincipalContext,
    id: &str,
    input: UpdateWorkflowInput,
) -> Result<OpenskyWorkflowDto, WorkflowError> {
    let host = state.host();
    let tenant_id = &principal.tenant_id;
    let clean_id = sanitize_workflow_id(id)?;
    let mut existing = get_workflow(host, tenant_id, &clean_id)
        .await?
        .ok_or_else(|| WorkflowError::NotFound(format!("workflow '{clean_id}' not found")))?;
    let draft = edit(state, principal, json!(input)).await?;
    if draft.keys.is_some()
        || draft.name.is_some() != input.name.is_some()
        || draft.description.is_some() != input.description.is_some()
        || draft.program.is_some() != (input.lines.is_some() || input.steps.is_some())
    {
        return Err(WorkflowError::Execution(
            "workflow decision changed unrequested fields".into(),
        ));
    }
    if let Some(name) = draft.name {
        existing.name = name;
    }
    if let Some(description) = draft.description {
        existing.description = description;
    }
    if let Some(program) = draft.program {
        existing.variables = program.variables;
        existing.steps = program.steps;
    }
    existing.version = existing.version.saturating_add(1);
    existing.updated_at_ms = now_ms();
    let value =
        serde_json::to_value(&existing).map_err(|e| WorkflowError::Storage(e.to_string()))?;
    host.storage_set(tenant_id, &workflow_key(&clean_id), value)
        .await
        .map_err(|e| WorkflowError::Storage(e.to_string()))?;
    Ok(existing)
}

pub async fn delete_workflow(
    host: &ScopedHostApi,
    tenant_id: &str,
    id: &str,
) -> Result<bool, WorkflowError> {
    let clean_id = sanitize_workflow_id(id)?;
    host.storage_delete(tenant_id, &workflow_key(&clean_id))
        .await
        .map_err(|e| WorkflowError::Storage(e.to_string()))
}

/// A policy may refuse a request. It cannot redirect a directive to a
/// different record, shadow an explicit ID or choose between duplicate names.
fn authorize_selection(
    workflows: &[OpenskyWorkflowDto],
    target: &str,
    index: usize,
) -> Result<(), WorkflowError> {
    let denied =
        || WorkflowError::Execution("workflow selection differs from submitted directive".into());
    let selected = workflows.get(index).ok_or_else(denied)?;
    let target = target.trim();
    let id = selected.id.eq_ignore_ascii_case(target);
    let name = target.to_lowercase();
    if target.is_empty()
        || (!id && selected.name.trim().to_lowercase() != name)
        || workflows.iter().enumerate().any(|(other, row)| {
            other != index
                && (row.id.eq_ignore_ascii_case(target)
                    || (!id && row.name.trim().to_lowercase() == name))
        })
    {
        return Err(denied());
    }
    Ok(())
}

pub async fn find_saved_workflow(
    state: &OpenskyState,
    principal: &PrincipalContext,
    target: &str,
) -> Result<OpenskyWorkflowDto, WorkflowError> {
    let mut workflows = load_workflows(state.host(), &principal.tenant_id).await?;
    let choice: WorkflowSelection = session(
        state,
        principal,
        "opensky.workflow_select",
        json!({
            "target":target,"items":references(&workflows)
        }),
    )
    .await
    .map_err(WorkflowError::Execution)?;
    match choice {
        WorkflowSelection::Found(index) => {
            authorize_selection(&workflows, target, index)?;
            Ok(workflows.swap_remove(index))
        }
        WorkflowSelection::Missing => Err(WorkflowError::NotFound(format!(
            "workflow '{target}' not found"
        ))),
        WorkflowSelection::Ambiguous(error) => Err(WorkflowError::Execution(error)),
    }
}

pub fn workflow_error_json(err: &WorkflowError) -> (u16, Value) {
    match err {
        WorkflowError::Conflict(m) => (409, json!({ "error": "WORKFLOW_CONFLICT", "message": m })),
        WorkflowError::Invalid(m) => (400, json!({ "error": "INVALID_WORKFLOW", "message": m })),
        WorkflowError::NotFound(m) => (404, json!({ "error": "WORKFLOW_NOT_FOUND", "message": m })),
        WorkflowError::Execution(m) => (
            409,
            json!({ "error": "WORKFLOW_EXECUTION_FAILED", "message": m }),
        ),
        WorkflowError::Storage(m) => (
            500,
            json!({ "error": "WORKFLOW_STORAGE_ERROR", "message": m }),
        ),
    }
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

    fn mk_wf(name: &str, line: &str) -> CreateWorkflowInput {
        CreateWorkflowInput {
            name: name.into(),
            description: String::new(),
            lines: Some(vec![line.into()]),
            steps: None,
        }
    }

    fn mk_rename(name: &str) -> UpdateWorkflowInput {
        UpdateWorkflowInput {
            name: Some(name.into()),
            description: None,
            lines: None,
            steps: None,
        }
    }

    async fn fixture() -> (HostKernel, Arc<OpenskyState>, PrincipalContext) {
        let kernel = HostKernel::new("desktop");
        kernel.attach_storage_port(Arc::new(InMemoryScopedStorage::new()));
        let port = Arc::new(DesktopControlPort::new(
            Arc::new(DesktopHardwareArbiter::new()),
            Arc::new(ConsentTokenRegistry::new()),
            Arc::new(FakeDesktopDriver::new()) as Arc<dyn DesktopNativeDriver>,
            Arc::new(FakeSurfaceBridge::new()) as Arc<dyn SurfaceBridgeTransport>,
        ));
        kernel.attach_desktop_port(port as Arc<dyn ScopedDesktopPort>);

        struct CaptureHostPlugin(Arc<std::sync::Mutex<Option<ScopedHostApi>>>);
        #[async_trait::async_trait]
        impl ZeroPrivilegePlugin for CaptureHostPlugin {
            fn manifest(&self) -> agistack_runtime::PluginManifestV2 {
                crate::manifest()
            }
            async fn activate(&self, host: &ScopedHostApi) -> agistack_runtime::RuntimeResult<()> {
                *self.0.lock().unwrap() = Some(host.clone());
                Ok(())
            }
        }

        let slot = Arc::new(std::sync::Mutex::new(None));
        let capture = Arc::new(CaptureHostPlugin(Arc::clone(&slot)));
        let grants = capture.manifest().permissions.required.clone();
        kernel
            .mount_plugin(capture, None, Some(grants))
            .await
            .unwrap();
        let host = slot.lock().unwrap().take().unwrap();
        let mut state = OpenskyState::new(host, None);
        state.legacy_policy = Some(agistack_opensky_plugin::policy::dispatch);
        (kernel, Arc::new(state), PrincipalContext::local_desktop())
    }

    #[tokio::test]
    async fn gestures_cross_record_review_and_save_without_becoming_an_unintended_click() {
        use crate::learning::{
            cancel_lesson, record_sanitized_action, review_lesson, save_lesson, start_lesson,
        };
        let (_kernel, state, principal) = fixture().await;
        for (index, kind) in [
            "click",
            "click_control",
            "double_click",
            "middle_click",
            "right_click",
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("gesture-{index}");
            let started = start_lesson(&state, &principal, &name).await.unwrap();
            let action = serde_json::from_value(json!({"action":kind,"effect":"none"})).unwrap();
            record_sanitized_action(&state, &principal.tenant_id, &action, Some("Save"), false);
            let draft = review_lesson(&state, &principal).await.unwrap();
            assert_ne!(draft.revision, started.revision);
            assert_eq!(draft.steps, [format!("{kind} Save")]);
            let stored =
                save_lesson(&state, &principal, None, None, draft.revision.as_deref()).await;
            if matches!(kind, "click" | "click_control") {
                assert!(!draft.failed);
                let workflow = stored.unwrap();
                let reread = get_workflow(state.host(), &principal.tenant_id, &workflow.id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(reread.steps[0].action, "click");
                assert_eq!(reread.steps[0].raw_line, draft.steps[0]);
            } else {
                assert!(draft.failed);
                assert!(matches!(stored, Err(WorkflowError::Invalid(_))));
                assert!(get_workflow(state.host(), &principal.tenant_id, &name)
                    .await
                    .unwrap()
                    .is_none());
                cancel_lesson(&state, &principal.tenant_id, draft.revision.as_deref())
                    .await
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn workflow_lookup_prefers_exact_id_and_rejects_ambiguous_duplicate_names() {
        let (_kernel, state, principal) = fixture().await;
        // 1. Exact ID must take precedence over another workflow whose name equals that ID.
        let first = create_workflow(&state, &principal, mk_wf("foo", "wait 1"))
            .await
            .unwrap();
        assert_eq!(first.id, "foo");
        update_workflow(&state, &principal, &first.id, mk_rename("z"))
            .await
            .unwrap();
        let second = create_workflow(&state, &principal, mk_wf("foo", "click NonExistentButton"))
            .await
            .unwrap();
        assert_ne!(second.id, "foo");
        let entries = [first.clone(), second.clone()];
        assert!(authorize_selection(&entries, "foo", 1).is_err());
        assert!(authorize_selection(&entries, "unknown", 0).is_err());
        assert!(authorize_selection(&entries, "foo", 9).is_err());
        let changed = run_checked(
            &state,
            &principal,
            &first.id,
            Default::default(),
            Some(&first),
        )
        .await
        .unwrap_err();
        assert!(matches!(changed, WorkflowError::Conflict(_)));
        let mut bad = first.steps.clone();
        bad[0].action = "unknown".into();
        assert!(validate_program(&bad).is_err());
        bad[0].action = "wait".into();
        bad[0].duration_ms = Some(15_001);
        assert!(validate_program(&bad).is_err());

        let cmd_req = |text: &str| OpenskyCommandRequest {
            text: text.into(),
            locale: Some("en".into()),
            source: Some("bar".into()),
            session_id: None,
            display_id: None,
            window_only: None,
        };
        let exact_id_resp =
            crate::commands::execute_command(&state, &principal, cmd_req("/workflow foo"))
                .await
                .expect("exact ID 'foo' must win over workflow named 'foo'");
        assert!(exact_id_resp.message.contains("Workflow 'z' executed"));

        // 2. Ambiguous duplicate names with no exact ID match must fail closed (HTTP 409).
        for slug in ["alpha", "beta"] {
            let wf = create_workflow(&state, &principal, mk_wf(slug, "wait 1"))
                .await
                .unwrap();
            update_workflow(&state, &principal, &wf.id, mk_rename("DailySync"))
                .await
                .unwrap();
        }
        let dup_err =
            crate::commands::execute_command(&state, &principal, cmd_req("/workflow DailySync"))
                .await
                .expect_err("duplicate workflow names must fail closed");
        assert_eq!(dup_err.0, 409);
        assert!(dup_err.1.contains("ambiguous_workflow_target"));

        // 3. Unique name match still succeeds, and unknown target returns 404.
        let unique_resp =
            crate::commands::execute_command(&state, &principal, cmd_req("/workflow z"))
                .await
                .expect("unique name 'z' should resolve cleanly");
        assert!(unique_resp.message.contains("Workflow 'z' executed"));

        let missing_err =
            crate::commands::execute_command(&state, &principal, cmd_req("/workflow missing"))
                .await
                .expect_err("unknown workflow must fail closed");
        assert_eq!(missing_err.0, 404);
    }
}
