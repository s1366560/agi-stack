//! The permission panel and the native tool catalog must observe the same helper.
use crate::{capabilities::Capabilities, CuaProvider, DshCuaEngine, DshCuaError};
use agistack_automation_control::Drain;
use agistack_cua_contracts::{CuaStatusDto, CuaSystemPermission, CuaSystemPermissionStateDto};
use std::sync::Arc;
use tokio::time::{timeout, Duration};

const CHECK_LIMIT: Duration = Duration::from_secs(5);

async fn probe(
    provider: &dyn CuaProvider,
) -> Result<(CuaSystemPermissionStateDto, Option<Capabilities>), DshCuaError> {
    let (status, raw) = timeout(CHECK_LIMIT, provider.probe()).await.map_err(|_| {
        DshCuaError::new("HELPER_TIMEOUT", "Computer Use permission check timed out")
    })?;
    let caps = raw.as_ref().map(Capabilities::from_response).transpose()?;
    Ok((status, caps))
}

fn ensure_requestable(provider: &dyn CuaProvider) -> Result<(), DshCuaError> {
    if provider.platform() != "darwin" {
        return Err(DshCuaError::new(
            "PERMISSION_ACTION_UNSUPPORTED",
            "This desktop does not expose a system permission dialog for this action",
        ));
    }
    Ok(())
}

impl DshCuaEngine {
    pub async fn status(&self) -> CuaStatusDto {
        let connected = self.system_status().await.is_ok_and(|s| s.helper_available);
        let (provider_name, platform) = self
            .registry
            .current()
            .map(|(name, provider)| (name, provider.platform().to_owned()))
            .unwrap_or_else(|| ("none".into(), crate::current_platform_tag().into()));
        let path = self
            .registry
            .handoff
            .lock()
            .expect("helper handoff")
            .path
            .clone()
            .unwrap_or_else(|| self.helper_bin.clone());
        CuaStatusDto {
            mounted: true,
            connected,
            mode: "dsh_wasm_service".into(),
            provider_name,
            platform,
            helper_bin: if path.is_empty() {
                "default".into()
            } else {
                path
            },
            system_input_blocked: self.permissions.system_input_blocked(),
            active_sessions: self.sessions.active_session_count(),
            input: None,
        }
    }

    async fn refresh(
        &self,
        provider: &Arc<dyn CuaProvider>,
    ) -> Result<CuaSystemPermissionStateDto, DshCuaError> {
        let result = probe(provider.as_ref()).await;
        if !result
            .as_ref()
            .is_ok_and(|(state, caps)| state.helper_available && caps.is_none())
        {
            self.registry
                .update_capabilities(provider, result.as_ref().ok().and_then(|(_, c)| c.clone()));
        }
        let (mut state, _) = result?;
        if let Some(warning) = self
            .registry
            .handoff
            .lock()
            .expect("helper handoff")
            .warning
        {
            state.recovery_guidance = Some(warning.into());
        }
        Ok(state)
    }

    pub async fn system_status(&self) -> Result<CuaSystemPermissionStateDto, DshCuaError> {
        let _check = self.registry.checking.lock().await;
        let (_, provider) = self.require_provider()?;
        self.refresh(&provider).await
    }

    pub async fn request_permission(
        &self,
        permission: CuaSystemPermission,
        locale: &str,
    ) -> Result<CuaSystemPermissionStateDto, DshCuaError> {
        let _check = self.registry.checking.lock().await;
        let (_, provider) = self.require_provider()?;
        ensure_requestable(provider.as_ref())?;
        self.registry.update_capabilities(&provider, None);
        provider.request_permission(permission, locale).await?;
        self.refresh(&provider).await
    }

    pub async fn open_settings(
        &self,
        permission: CuaSystemPermission,
        locale: &str,
    ) -> Result<(), DshCuaError> {
        let _check = self.registry.checking.lock().await;
        let (_, provider) = self.require_provider()?;
        ensure_requestable(provider.as_ref())?;
        provider.open_settings(permission, locale).await
    }

    /// Only published revisions call this. The candidate can only answer a
    /// capability probe until all old invocations have ended and drained.
    pub async fn replace_helper(
        &self,
        candidate: Arc<dyn CuaProvider>,
        path: String,
    ) -> Result<(), DshCuaError> {
        let _idle = self.registry.operations.write().await;
        let _check = self.registry.checking.lock().await;
        let caps = match probe(candidate.as_ref()).await {
            Ok((status, caps)) if status.helper_available => caps,
            _ => {
                self.registry.handoff.lock().expect("helper handoff").warning =
                    Some("The new helper failed its startup check. The previous version is still selected.");
                return Err(DshCuaError::new(
                    "HELPER_START_FAILED",
                    "Failed to start the new Computer Use helper",
                ));
            }
        };
        {
            let mut state = self.registry.handoff.lock().expect("helper handoff");
            state.input_blocked = true;
            state.warning = Some("Input release is unconfirmed. Check held keys and buttons before retrying the update.");
        }
        if !self.drain().await {
            return Err(DshCuaError::new(
                "INPUT_RELEASE_UNCONFIRMED",
                "Previous helper could not release all held inputs",
            ));
        }
        self.registry.replace(candidate, caps);
        let mut state = self.registry.handoff.lock().expect("helper handoff");
        state.path = Some(path);
        state.input_blocked = false;
        state.warning = None;
        Ok(())
    }
}
