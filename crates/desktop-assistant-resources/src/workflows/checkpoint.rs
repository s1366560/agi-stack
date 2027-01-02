//! Only permission waits are resumable. Never persist typed values, the
//! bound step list, control handles, credentials, screenshots or window text.

use agistack_opensky_contracts::{
    OpenskyPendingWorkflowDto, OpenskyWorkflowDto, OpenskyWorkflowRunRequest,
};
use agistack_runtime::PrincipalContext;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::WorkflowError;
use crate::guard::verify::query_foreground_identity;
use crate::plugin::OpenskyState;

#[derive(Serialize, Deserialize)]
pub(crate) struct Checkpoint {
    pub pending: OpenskyPendingWorkflowDto,
    version: u32,
    updated_at_ms: u64,
    foreground: Option<String>,
    display_id: Option<String>,
    locked_window: Option<String>,
    window_only: bool,
}

fn key(principal: &PrincipalContext) -> String {
    format!(
        "opensky:wait:{:x}",
        Sha256::digest(principal.user_id.as_bytes())
    )
}

fn storage(err: impl std::fmt::Display) -> WorkflowError {
    WorkflowError::Storage(err.to_string())
}

pub(super) fn conflict(message: &str) -> WorkflowError {
    WorkflowError::Execution(message.into())
}

pub(crate) async fn load(
    state: &OpenskyState,
    principal: &PrincipalContext,
) -> Result<Option<Checkpoint>, WorkflowError> {
    state
        .host()
        .storage_get(&principal.tenant_id, &key(principal))
        .await
        .map_err(storage)?
        .map(serde_json::from_value)
        .transpose()
        .map_err(storage)
}

pub(super) async fn clear(
    state: &OpenskyState,
    principal: &PrincipalContext,
) -> Result<(), WorkflowError> {
    state
        .host()
        .storage_delete(&principal.tenant_id, &key(principal))
        .await
        .map_err(storage)
        .map(|_| ())
}

pub(crate) async fn foreground(
    state: &OpenskyState,
    principal: &PrincipalContext,
) -> Option<String> {
    let fg = query_foreground_identity(state.host(), principal)
        .await
        .ok()?;
    if fg.pid == 0 || fg.window_id.is_empty() || fg.identity_hash.is_empty() {
        return None;
    }
    let digest = Sha256::digest(serde_json::to_vec(&fg).ok()?);
    Some(format!("{digest:x}"))
}

impl Checkpoint {
    pub(super) fn new(
        state: &OpenskyState,
        wf: &OpenskyWorkflowDto,
        req: &OpenskyWorkflowRunRequest,
    ) -> Self {
        Self {
            pending: OpenskyPendingWorkflowDto {
                run_id: format!("run-{}", uuid::Uuid::new_v4()),
                workflow_id: wf.id.clone(),
                step_index: 0,
                total_steps: wf.steps.len(),
                permission: String::new(),
                outcome_unknown: false,
            },
            version: wf.version,
            updated_at_ms: wf.updated_at_ms,
            foreground: None,
            display_id: req
                .display_id
                .clone()
                .or_else(|| state.selected_display_id()),
            locked_window: state.locked_window_id(),
            window_only: req.window_only.unwrap_or(false) || state.window_only_enabled(),
        }
    }

    async fn save(
        &self,
        state: &OpenskyState,
        principal: &PrincipalContext,
    ) -> Result<(), WorkflowError> {
        state
            .host()
            .storage_set(
                &principal.tenant_id,
                &key(principal),
                serde_json::to_value(self).map_err(storage)?,
            )
            .await
            .map_err(storage)
    }

    pub(super) async fn pause(
        &mut self,
        state: &OpenskyState,
        principal: &PrincipalContext,
        idx: usize,
        permission: &str,
    ) -> Result<(), WorkflowError> {
        self.pending.step_index = idx;
        self.pending.permission = permission.to_owned();
        self.pending.outcome_unknown = false;
        self.foreground = foreground(state, principal).await;
        self.save(state, principal).await
    }

    pub(super) async fn validate(
        &self,
        state: &OpenskyState,
        principal: &PrincipalContext,
        wf: &OpenskyWorkflowDto,
        req: &OpenskyWorkflowRunRequest,
    ) -> Result<(), WorkflowError> {
        if self.pending.outcome_unknown
            || self.pending.workflow_id != wf.id
            || self.version != wf.version
            || self.updated_at_ms != wf.updated_at_ms
            || self.pending.step_index >= wf.steps.len()
        {
            return Err(conflict(
                "Workflow changed or previous action outcome unknown. Verify the result first.",
            ));
        }
        let current = Self::new(state, wf, req);
        if self.foreground.is_none()
            || self.foreground != foreground(state, principal).await
            || self.display_id != current.display_id
            || self.locked_window != current.locked_window
            || self.window_only != current.window_only
        {
            return Err(conflict("Target changed. Restore the original application, window and display before continuing."));
        }
        Ok(())
    }

    /// Consume the pending slot before dispatch. A crash in or after the
    /// native call leaves an indeterminate outcome, never another replay.
    pub(super) async fn claim(
        &mut self,
        state: &OpenskyState,
        principal: &PrincipalContext,
        idx: usize,
    ) -> Result<(), WorkflowError> {
        self.pending.step_index = idx;
        self.pending.outcome_unknown = true;
        self.save(state, principal).await
    }
}
